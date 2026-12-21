//! Unprivileged Wayland primary input backend using XDG Desktop Portal `RemoteDesktop` + EIS (`libei`).
//!
//! Uses pure-Rust `ashpd` (over `zbus`) for portal negotiation and `reis` for the Emulated Input
//! (EI) wire protocol, keeping the portal `Session` alive for the full lifetime of the driver and
//! closing it cleanly on drop.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ashpd::desktop::remote_desktop::{
    ConnectToEISOptions, DeviceType, RemoteDesktop, SelectDevicesOptions, StartOptions,
};
use ashpd::desktop::{CreateSessionOptions, PersistMode, Session};
use enigo::{Axis, Button, Coordinate, Direction, Key};
use reis::ei::{self, Connection};
use reis::handshake::{EiHandshaker, HandshakeResp};
use reis::{Interface as ReisInterface, Object, PendingRequestResult};
use tracing::{debug, warn};
use xkbcommon::xkb;

use crate::PlatformError;
use crate::display::DisplayInfo;
use crate::input::{InputDriver, InputGuard, InvalidatedHolds};
use crate::linux_evdev::{EvdevKey, KEY_LEFTSHIFT, evdev_button_code, evdev_for_key};

const PORTAL_PROBE_TIMEOUT: Duration = Duration::from_millis(750);
const PORTAL_CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
const PORTAL_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const EIS_SETUP_TIMEOUT: Duration = Duration::from_secs(5);
const EIS_FLUSH_TIMEOUT: Duration = Duration::from_secs(1);
const LIBEI_SOCKET_PROBE_TIMEOUT: Duration = Duration::from_millis(200);
const MAX_KEYMAP_BYTES: usize = 4 * 1024 * 1024;
const MAX_IN_FLIGHT_PROBES: usize = 2;

static IN_FLIGHT_PROBES: AtomicUsize = AtomicUsize::new(0);

struct ProbeSlotGuard;

impl Drop for ProbeSlotGuard {
    fn drop(&mut self) {
        IN_FLIGHT_PROBES.fetch_sub(1, Ordering::AcqRel);
    }
}

fn acquire_probe_slot() -> Option<ProbeSlotGuard> {
    let mut current = IN_FLIGHT_PROBES.load(Ordering::Acquire);
    loop {
        if current >= MAX_IN_FLIGHT_PROBES {
            return None;
        }
        match IN_FLIGHT_PROBES.compare_exchange_weak(current, current + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Some(ProbeSlotGuard),
            Err(actual) => current = actual,
        }
    }
}

/// Resolves `$LIBEI_SOCKET` using the same relative-to-`$XDG_RUNTIME_DIR` rule as `reis`.
pub(crate) fn resolve_libei_socket_path(
    libei_socket: Option<&OsStr>,
    xdg_runtime_dir: Option<&OsStr>,
) -> Option<PathBuf> {
    let raw = libei_socket.filter(|v| !v.is_empty())?;
    let path = PathBuf::from(raw);
    if path.is_relative() {
        let runtime_dir = xdg_runtime_dir.filter(|v| !v.is_empty())?;
        Some(PathBuf::from(runtime_dir).join(path))
    } else {
        Some(path)
    }
}

fn is_socket_file(path: &Path) -> bool {
    std::fs::metadata(path).map(|m| m.file_type().is_socket()).unwrap_or(false)
}

/// Connects to an `AF_UNIX / SOCK_STREAM` socket with a bounded timeout so a stale or wedged
/// `$LIBEI_SOCKET` never hangs detection or startup.
///
/// Retries `EAGAIN` (full Unix domain listen queue) within the deadline and verifies peer
/// attachment with `getpeername` before returning success so a saturated accept queue cannot be
/// mistaken for an established connection.
pub(crate) fn connect_unix_stream_with_timeout(path: &Path, timeout: Duration) -> io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    let deadline = Instant::now() + timeout;

    // SAFETY: `sockaddr_un` is a plain C struct safe to zero-initialize.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let max_len = addr.sun_path.len();
    if bytes.is_empty() || bytes.len() >= max_len || bytes.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid Unix socket path"));
    }
    for (dst, &src) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *dst = src as libc::c_char;
    }
    let path_offset = std::mem::offset_of!(libc::sockaddr_un, sun_path);
    let addr_len = (path_offset + bytes.len() + 1) as libc::socklen_t;

    loop {
        // SAFETY: `socket` returns a new fd or -1 on error; wrapped immediately in `OwnedFd`.
        let raw_fd =
            unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw_fd` was just created by `socket()` and is owned exclusively here.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        // SAFETY: `addr` is initialized for `addr_len` bytes and `fd` is a valid AF_UNIX socket.
        let rc = unsafe { libc::connect(fd.as_raw_fd(), (&raw const addr).cast::<libc::sockaddr>(), addr_len) };
        if rc == 0 {
            return Ok(UnixStream::from(fd));
        }

        let err = io::Error::last_os_error();
        let raw = err.raw_os_error();
        if raw == Some(libc::EAGAIN) {
            // On Linux, `AF_UNIX` `SOCK_STREAM` returns `EAGAIN` when the server's accept queue
            // is full; retry briefly until the deadline expires rather than polling an unconnected fd.
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out connecting to EIS socket (queue full)"));
            }
            std::thread::sleep(remaining.min(Duration::from_millis(5)));
            continue;
        }
        if raw != Some(libc::EINPROGRESS) {
            return Err(err);
        }

        poll_fd_events(fd.as_raw_fd(), libc::POLLOUT, deadline)
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timed out connecting to EIS socket"))?;

        let mut so_error: libc::c_int = 0;
        let mut opt_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `so_error` is a valid `c_int` buffer matching `opt_len`.
        let opt_rc = unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                (&raw mut so_error).cast::<libc::c_void>(),
                &raw mut opt_len,
            )
        };
        if opt_rc != 0 {
            return Err(io::Error::last_os_error());
        }
        if so_error != 0 {
            return Err(io::Error::from_raw_os_error(so_error));
        }

        // Verify the socket is actually connected to a peer (guards against POLLOUT|POLLHUP with SO_ERROR=0).
        // SAFETY: `peer` is a plain C struct safe to zero-initialize.
        let mut peer: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        let mut peer_len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
        // SAFETY: `peer` is valid writable storage of `peer_len` bytes.
        let peer_rc =
            unsafe { libc::getpeername(fd.as_raw_fd(), (&raw mut peer).cast::<libc::sockaddr>(), &raw mut peer_len) };
        if peer_rc != 0 {
            return Err(io::Error::last_os_error());
        }

        return Ok(UnixStream::from(fd));
    }
}

fn has_session_dbus_hint() -> bool {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return is_socket_file(&PathBuf::from(runtime_dir).join("bus"));
    }
    false
}

/// Non-interactively probes whether Wayland Portal `RemoteDesktop` (v2+ with EIS and pointer +
/// keyboard support) or a live `$LIBEI_SOCKET` is available.
///
/// Safe to invoke synchronously from inside or outside a Tokio runtime; never triggers a user
/// permission dialog and bounds D-Bus and socket I/O with short timeouts.
pub(crate) fn is_portal_eis_available() -> bool {
    if let Some(path) = resolve_libei_socket_path(
        std::env::var_os("LIBEI_SOCKET").as_deref(),
        std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
    ) && connect_unix_stream_with_timeout(&path, LIBEI_SOCKET_PROBE_TIMEOUT).is_ok()
    {
        return true;
    }

    if !has_session_dbus_hint() {
        return false;
    }

    let Some(slot) = acquire_probe_slot() else {
        return false;
    };

    let (tx, rx) = mpsc::channel::<bool>();
    let spawned = std::thread::Builder::new().name("opendyv-portal-probe".into()).spawn(move || {
        let _slot = slot;
        let ok = probe_remote_desktop_portal_blocking(PORTAL_PROBE_TIMEOUT);
        let _ = tx.send(ok);
    });
    if spawned.is_err() {
        return false;
    }

    rx.recv_timeout(PORTAL_PROBE_TIMEOUT).unwrap_or(false)
}

fn probe_remote_desktop_portal_blocking(timeout: Duration) -> bool {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_io().enable_time().build() else {
        return false;
    };
    rt.block_on(async move {
        let probe = async {
            // Use a fresh per-probe zbus connection so we never populate ashpd's process-global
            // `OnceLock<zbus::Connection>` on a short-lived runtime.
            let conn = ashpd::zbus::Connection::session().await.ok()?;
            let proxy = RemoteDesktop::with_connection(conn).await.ok()?;
            if proxy.version() < 2 {
                debug!(
                    "XDG Desktop Portal RemoteDesktop v{} does not support ConnectToEIS (requires v2+)",
                    proxy.version()
                );
                return Some(false);
            }
            let devices = proxy.available_device_types().await.ok()?;
            let supported = devices.contains(DeviceType::POINTER | DeviceType::KEYBOARD);
            debug!(
                "XDG Desktop Portal RemoteDesktop v{} available_device_types={:?} supported={}",
                proxy.version(),
                devices,
                supported
            );
            Some(supported)
        };
        tokio::time::timeout(timeout, probe).await.ok().flatten().unwrap_or(false)
    })
}

struct PortalSessionGuard {
    runtime: tokio::runtime::Runtime,
    session: Session<RemoteDesktop>,
}

impl Drop for PortalSessionGuard {
    fn drop(&mut self) {
        let _ = self.runtime.block_on(async { tokio::time::timeout(PORTAL_CLOSE_TIMEOUT, self.session.close()).await });
    }
}

#[derive(Debug, Default, Clone)]
struct SeatData {
    name: Option<String>,
    capabilities: HashMap<String, u64>,
    bound: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum DeviceState {
    #[default]
    Paused,
    Resumed,
    Emulating,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct DeviceRegion {
    offset_x: u32,
    offset_y: u32,
    width: u32,
    height: u32,
    scale: f32,
}

impl DeviceRegion {
    fn contains_point(&self, x: i32, y: i32) -> bool {
        if x < 0 || y < 0 {
            return false;
        }
        let ux = x as u64;
        let uy = y as u64;
        let x0 = u64::from(self.offset_x);
        let y0 = u64::from(self.offset_y);
        let x1 = x0.saturating_add(u64::from(self.width));
        let y1 = y0.saturating_add(u64::from(self.height));
        ux >= x0 && ux < x1 && uy >= y0 && uy < y1
    }

    fn matches_display_exact(&self, display: &DisplayInfo) -> bool {
        display.x >= 0
            && display.y >= 0
            && self.offset_x == display.x as u32
            && self.offset_y == display.y as u32
            && self.width == display.width
            && self.height == display.height
    }

    fn covers_display(&self, display: &DisplayInfo) -> bool {
        if display.x < 0 || display.y < 0 || display.width == 0 || display.height == 0 {
            return false;
        }
        let dx0 = display.x as u64;
        let dy0 = display.y as u64;
        let dx1 = dx0.saturating_add(u64::from(display.width));
        let dy1 = dy0.saturating_add(u64::from(display.height));
        let rx0 = u64::from(self.offset_x);
        let ry0 = u64::from(self.offset_y);
        let rx1 = rx0.saturating_add(u64::from(self.width));
        let ry1 = ry0.saturating_add(u64::from(self.height));
        dx0 >= rx0 && dy0 >= ry0 && dx1 <= rx1 && dy1 <= ry1
    }
}

#[derive(Debug, Default, Clone)]
struct DeviceData {
    name: Option<String>,
    device_type: Option<ei::device::DeviceType>,
    interfaces: HashMap<String, Object>,
    state: DeviceState,
    regions: Vec<DeviceRegion>,
    done: bool,
}

impl DeviceData {
    fn interface<T: ReisInterface>(&self) -> Option<T> {
        self.interfaces.get(T::NAME)?.clone().downcast()
    }
}

struct XkbKeyboardState {
    keymap: xkb::Keymap,
    depressed: u32,
    latched: u32,
    locked: u32,
    active_group: u32,
    injected_shift: bool,
    shift_release: Option<ei::Callback>,
}

impl XkbKeyboardState {
    fn shift_mask(&self) -> u32 {
        let index = self.keymap.mod_get_index("Shift");
        if index == xkb::MOD_INVALID { 0 } else { 1u32 << index }
    }
}

enum KeyboardKeymap {
    Valid(XkbKeyboardState),
    Invalid(String),
}

/// Pure-Rust EIS protocol client implementing [`InputDriver`].
///
/// Constructed either from an XDG Desktop Portal `ConnectToEIS` file descriptor (via
/// [`PortalEisDriver::connect`]) or directly from any Unix socket stream (e.g. `$LIBEI_SOCKET`
/// or an in-process `reis::eis` mock server in tests).
pub(crate) struct EisClient {
    context: ei::Context,
    connection: Connection,
    expected_display: DisplayInfo,
    seats: HashMap<ei::Seat, SeatData>,
    devices: HashMap<ei::Device, DeviceData>,
    keyboards: HashMap<ei::Keyboard, KeyboardKeymap>,
    pressed_keys: HashMap<Key, (ei::Device, ei::Keyboard, u32)>,
    pressed_buttons: HashMap<Button, (ei::Device, ei::Button, u32)>,
    pending_syncs: HashMap<ei::Callback, bool>,
    disconnect: Option<(ei::connection::DisconnectReason, Option<String>)>,
    pinned_abs_pointer: Option<ei::Device>,
    abs_pointer_ambiguous: bool,
    abs_pointer_unmatched: bool,
    setup_complete: bool,
    first_keyboard_deadline: Option<Instant>,
    layout_invalidated: bool,
    transport_failed: bool,
    invalidated_holds: InvalidatedHolds,
    last_serial: u32,
    sequence: u32,
    shift_held: bool,
    #[cfg(test)]
    after_flush: Option<Box<dyn FnMut() + Send>>,
}

// SAFETY: Each input worker or ghost user handle exclusively owns its client and keymaps.
// They are never shared concurrently across threads. `xkb::Keymap` wraps a refcounted C pointer
// whose `libxkbcommon` struct is immutable once compiled.
unsafe impl Send for EisClient {}

impl EisClient {
    pub(crate) fn connect_ghost(socket: &Path, display: DisplayInfo) -> Result<Self, PlatformError> {
        let stream = connect_unix_stream_with_timeout(socket, EIS_SETUP_TIMEOUT)
            .map_err(|err| PlatformError::Input(format!("ghost EIS connection failed: {err}")))?;
        Self::from_stream(stream, display, EIS_SETUP_TIMEOUT)
    }

    pub(crate) fn ghost_user_key(&mut self, key: Key, pressed: bool) -> Result<(), PlatformError> {
        if !pressed {
            if !self.pressed_keys.contains_key(&key) {
                return self.prepare_for_input(&|| false);
            }
            return self.key(key, Direction::Release);
        }
        self.prepare_for_input(&|| false)?;
        self.press_key(key, &|| false, |client, keyboard| {
            if !matches!(client.keyboards.get(keyboard), Some(KeyboardKeymap::Valid(_))) {
                return Err(PlatformError::Input("ghost keyboard has no usable keymap".into()));
            }
            // The ghost installs a fixed US keymap. A user's A key stays A under Caps Lock.
            evdev_for_key(key)
        })
    }

    pub(crate) fn release_ghost_input(&mut self) -> Result<(), PlatformError> {
        for button in self.pressed_buttons.keys().copied().collect::<Vec<_>>() {
            self.button(button, Direction::Release)?;
        }
        let mut keys: Vec<_> = self.pressed_keys.keys().copied().collect();
        keys.sort_by_key(|&key| crate::input::is_modifier_key(key));
        for key in keys {
            self.key(key, Direction::Release)?;
        }
        self.sync_roundtrip(Instant::now() + EIS_SETUP_TIMEOUT)
    }

    pub(crate) fn from_stream(
        stream: UnixStream,
        expected_display: DisplayInfo,
        timeout: Duration,
    ) -> Result<Self, PlatformError> {
        let context = ei::Context::new(stream)
            .map_err(|e| PlatformError::Input(format!("failed to initialize EIS context: {e}")))?;
        Self::from_context(context, expected_display, timeout)
    }

    fn from_context(
        context: ei::Context,
        expected_display: DisplayInfo,
        timeout: Duration,
    ) -> Result<Self, PlatformError> {
        let deadline = Instant::now() + timeout;
        let HandshakeResp { connection, serial, .. } = handshake_with_deadline(&context, "opendyv", deadline)?;

        let mut client = Self {
            context,
            connection,
            expected_display,
            seats: HashMap::new(),
            devices: HashMap::new(),
            keyboards: HashMap::new(),
            pressed_keys: HashMap::new(),
            pressed_buttons: HashMap::new(),
            pending_syncs: HashMap::new(),
            disconnect: None,
            pinned_abs_pointer: None,
            abs_pointer_ambiguous: false,
            abs_pointer_unmatched: false,
            setup_complete: false,
            first_keyboard_deadline: None,
            layout_invalidated: false,
            transport_failed: false,
            invalidated_holds: InvalidatedHolds::default(),
            last_serial: serial,
            sequence: 1,
            shift_held: false,
            #[cfg(test)]
            after_flush: None,
        };

        client.setup_seats_and_devices(deadline)?;
        if client.expected_display.scale_factor.fract() != 0.0 {
            client.active_pinned_abs_pointer()?;
        }
        Ok(client)
    }

    pub(crate) fn is_transport_failed(&self) -> bool {
        self.transport_failed
    }

    fn next_sequence(&mut self) -> u32 {
        let seq = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        if self.sequence == 0 {
            self.sequence = 1;
        }
        seq
    }

    fn wait_writable(&mut self, deadline: Instant, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        let ready =
            poll_fd_events_cancellable(self.context.as_raw_fd(), libc::POLLOUT, deadline, &|| guard.is_cancelled())
                .map_err(|err| {
                    if err.kind() != io::ErrorKind::TimedOut {
                        self.transport_failed = true;
                    }
                    PlatformError::Input(format!("EIS socket wait failed: {err}"))
                })?;
        (|| !ready || guard.is_cancelled()).check_cancelled()
    }

    // reis cannot retract a queued request. Wait before encoding input so ordinary cancellation
    // leaves the connection reusable. Abandon a partial write rather than replay it on the next command.
    fn before_input(&mut self, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        self.wait_writable(Instant::now() + EIS_FLUSH_TIMEOUT, guard)?;
        guard.before_dispatch()?;
        self.drain_incoming_nonblocking(guard)?;
        self.check_connected()
    }

    fn is_emulating(&self, device: &ei::Device, interface: &impl ReisInterface) -> bool {
        device.is_alive()
            && interface.as_object().is_alive()
            && self.devices.get(device).is_some_and(|data| data.state == DeviceState::Emulating)
    }

    fn before_step(
        &mut self,
        device: &ei::Device,
        interface: &impl ReisInterface,
        guard: &dyn InputGuard,
    ) -> Result<(), PlatformError> {
        self.before_input(guard)?;
        if !self.is_emulating(device, interface) {
            return Err(PlatformError::Input("EIS device changed during input".into()));
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), PlatformError> {
        self.flush_input(&|| false)
    }

    fn flush_input(&mut self, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        self.flush_pending(guard).inspect_err(|_| self.transport_failed = true)?;
        #[cfg(test)]
        if let Some(after_flush) = &mut self.after_flush {
            after_flush();
        }
        Ok(())
    }

    fn flush_pending(&mut self, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        let deadline = Instant::now() + EIS_FLUSH_TIMEOUT;
        while !self.try_flush()? {
            self.wait_writable(deadline, guard)?;
        }
        Ok(())
    }

    fn try_flush(&mut self) -> Result<bool, PlatformError> {
        match self.context.flush() {
            Ok(()) => Ok(true),
            Err(err) if matches!(err.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) => Ok(false),
            Err(err) => {
                self.transport_failed = true;
                Err(PlatformError::Input(format!(
                    "failed to flush EIS socket ({err}); closing connection to prevent stale input"
                )))
            }
        }
    }

    fn check_connected(&self) -> Result<(), PlatformError> {
        if self.transport_failed {
            return Err(PlatformError::Input(
                "EIS transport failed on an earlier flush; connection closed to prevent stale input".into(),
            ));
        }
        if let Some((reason, explanation)) = &self.disconnect {
            let detail = explanation.as_deref().filter(|s| !s.is_empty()).unwrap_or("no details");
            return Err(PlatformError::Input(format!("EIS connection disconnected ({reason:?}): {detail}")));
        }
        Ok(())
    }

    fn setup_seats_and_devices(&mut self, deadline: Instant) -> Result<(), PlatformError> {
        // Roundtrip 1: receive initial seat advertisements and bind all supported capabilities.
        self.sync_roundtrip(deadline)?;
        self.check_connected()?;

        // A compositor may acknowledge sync before it finishes advertising the first seat.
        while !self.seats.values().any(|seat| seat.bound) {
            poll_fd_events(self.context.as_raw_fd(), libc::POLLIN, deadline)?;
            self.drain_incoming_nonblocking(&|| false)?;
            self.check_connected()?;
        }

        // Roundtrip 2: receive devices, interfaces, regions, keymaps, and `device.done`
        // (which triggers `device.ready()` on EIS device v3+).
        self.sync_roundtrip(deadline)?;
        self.check_connected()?;

        // A sync reply can precede asynchronous device creation after seat.bind.
        // Wait for the first complete device, using the original setup deadline.
        while !self.devices.values().any(|device| device.done) {
            poll_fd_events(self.context.as_raw_fd(), libc::POLLIN, deadline)?;
            self.drain_incoming_nonblocking(&|| false)?;
            self.check_connected()?;
        }

        // Roundtrip 3: allow EIS device v3 servers to send `resumed` after `device.ready()`.
        if self.devices.values().any(|d| d.state == DeviceState::Paused) {
            self.sync_roundtrip(deadline)?;
            self.check_connected()?;
        }

        // Do not delay pointer-only commands while a separate keyboard is starting up.
        if self.seats.values().any(|seat| seat.bound && seat.capabilities.contains_key("ei_keyboard")) {
            self.first_keyboard_deadline = Some(deadline);
        }

        // Pin the absolute pointer device uniquely matching the selected display geometry before
        // marking setup complete so any subsequent hotplug/reconfiguration invalidates coordinates.
        self.pin_absolute_pointer_device();
        self.setup_complete = true;

        // Start emulating on every resumed virtual device.
        self.start_resumed_devices()?;
        self.flush()?;
        self.drain_incoming_nonblocking(&|| false)?;
        self.check_connected()?;

        if self.devices.is_empty() {
            return Err(PlatformError::Input(
                "EIS server advertised no input devices after binding seat capabilities".into(),
            ));
        }

        Ok(())
    }

    fn pin_absolute_pointer_device(&mut self) {
        let abs_devices: Vec<(ei::Device, &DeviceData)> = self
            .devices
            .iter()
            .filter(|(dev, data)| dev.is_alive() && data.interface::<ei::PointerAbsolute>().is_some())
            .map(|(dev, data)| (dev.clone(), data))
            .collect();

        if abs_devices.is_empty() {
            self.pinned_abs_pointer = None;
            self.abs_pointer_ambiguous = false;
            self.abs_pointer_unmatched = false;
            return;
        }

        // 1. Prefer an exact region match for the selected display's logical rectangle.
        let exact: Vec<ei::Device> = abs_devices
            .iter()
            .flat_map(|(dev, data)| {
                data.regions.iter().filter(|r| r.matches_display_exact(&self.expected_display)).map(|_| dev.clone())
            })
            .collect();
        if exact.len() == 1 {
            self.pinned_abs_pointer = exact.into_iter().next();
            self.abs_pointer_ambiguous = false;
            self.abs_pointer_unmatched = false;
            return;
        }
        if exact.len() > 1 {
            self.pinned_abs_pointer = None;
            self.abs_pointer_ambiguous = true;
            self.abs_pointer_unmatched = false;
            return;
        }

        // 2. Otherwise require a unique device whose advertised region fully covers the selected display.
        let covering: Vec<ei::Device> = abs_devices
            .iter()
            .filter(|(_, data)| {
                self.expected_display.scale_factor.fract() == 0.0
                    && data.regions.iter().any(|r| r.covers_display(&self.expected_display))
            })
            .map(|(dev, _)| dev.clone())
            .collect();
        if covering.len() == 1 {
            self.pinned_abs_pointer = covering.into_iter().next();
            self.abs_pointer_ambiguous = false;
            self.abs_pointer_unmatched = false;
            return;
        }
        if covering.len() > 1 {
            self.pinned_abs_pointer = None;
            self.abs_pointer_ambiguous = true;
            self.abs_pointer_unmatched = false;
            return;
        }

        // Do not pin an absolute pointer device without a verified region covering the selected
        // display (zero-region or partially overlapping devices cannot guarantee target output).
        self.pinned_abs_pointer = None;
        self.abs_pointer_ambiguous = false;
        self.abs_pointer_unmatched = true;
    }

    fn sync_roundtrip(&mut self, deadline: Instant) -> Result<(), PlatformError> {
        let cb = self.connection.sync(1);
        self.pending_syncs.insert(cb.clone(), false);
        self.flush()?;

        loop {
            self.drain_incoming_nonblocking(&|| false)?;
            self.check_connected()?;
            if self.pending_syncs.get(&cb).copied().unwrap_or(false) {
                self.pending_syncs.remove(&cb);
                return Ok(());
            }
            if Instant::now() >= deadline {
                self.pending_syncs.remove(&cb);
                return Err(PlatformError::Input("timed out waiting for EIS sync callback".into()));
            }
            poll_fd_events(self.context.as_raw_fd(), libc::POLLIN, deadline)?;
        }
    }

    fn drain_incoming_nonblocking(&mut self, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        self.check_connected()?;
        // First drain any events already buffered in `reis` from an earlier read (e.g. handshake).
        self.drain_buffered_events(guard)?;
        if self.disconnect.is_some() || self.transport_failed {
            return Ok(());
        }
        loop {
            guard.check_cancelled()?;
            // NOTE: `reis::ei::Context::read()` returns `Ok(0)` on `EAGAIN`/`EWOULDBLOCK` and
            // `Err(ErrorKind::UnexpectedEof)` on actual EOF.
            match self.context.read() {
                Ok(0) => break,
                Ok(_) => {
                    self.drain_buffered_events(guard)?;
                    if self.disconnect.is_some() || self.transport_failed {
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                    self.drain_buffered_events(guard)?;
                    if self.disconnect.is_some() {
                        break;
                    }
                    self.transport_failed = true;
                    return Err(PlatformError::Input("EIS server closed the connection (EOF)".into()));
                }
                Err(err) => {
                    self.transport_failed = true;
                    return Err(PlatformError::Input(format!("failed reading from EIS socket: {err}")));
                }
            }
        }
        Ok(())
    }

    fn drain_buffered_events(&mut self, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        while let Some(result) = self.context.pending_event() {
            let event = match result {
                PendingRequestResult::Request(event) => event,
                PendingRequestResult::ParseError(err) => {
                    self.transport_failed = true;
                    return Err(PlatformError::Input(format!("EIS protocol parse error: {err}")));
                }
                PendingRequestResult::InvalidObject(id) => {
                    warn!("Ignoring EIS event for unknown object id {id}");
                    continue;
                }
            };
            self.handle_event(event)?;
            guard.check_cancelled()?;
        }
        Ok(())
    }

    fn flush_control(&mut self) -> Result<(), PlatformError> {
        if self.setup_complete {
            // Hold invalidation runs without a command predicate. Defer blocked control replies
            // until prepare_for_input can wait for them cancellably.
            self.try_flush()?;
            Ok(())
        } else {
            self.flush()
        }
    }

    fn handle_event(&mut self, event: ei::Event) -> Result<(), PlatformError> {
        match event {
            ei::Event::Handshake(_, _) => {
                debug!("Ignoring unexpected post-handshake EIS handshake event");
            }
            ei::Event::Connection(_, ev) => match ev {
                ei::connection::Event::Disconnected { last_serial, reason, explanation } => {
                    self.last_serial = last_serial;
                    self.seats.clear();
                    self.devices.clear();
                    self.keyboards.clear();
                    self.pressed_keys.clear();
                    self.pressed_buttons.clear();
                    self.pinned_abs_pointer = None;
                    self.shift_held = false;
                    self.invalidated_holds.all = true;
                    self.disconnect = Some((reason, explanation));
                }
                ei::connection::Event::Seat { seat } => {
                    self.seats.insert(seat, SeatData::default());
                }
                ei::connection::Event::InvalidObject { last_serial, invalid_id } => {
                    self.last_serial = last_serial;
                    warn!("EIS server reported invalid object id {invalid_id} at serial {last_serial}");
                }
                ei::connection::Event::Ping { ping } if ping.is_alive() => {
                    ping.done(0);
                    self.flush_control()?;
                }
                _ => {}
            },
            ei::Event::Callback(cb, ei::callback::Event::Done { .. }) => {
                if let Some(done) = self.pending_syncs.get_mut(&cb) {
                    *done = true;
                }
                for keyboard in self.keyboards.values_mut() {
                    if let KeyboardKeymap::Valid(state) = keyboard
                        && state.shift_release.as_ref() == Some(&cb)
                    {
                        state.shift_release = None;
                    }
                }
            }
            ei::Event::Seat(seat, ev) => match ev {
                ei::seat::Event::Destroyed { serial } => {
                    self.last_serial = serial;
                    self.seats.remove(&seat);
                    self.pressed_keys.clear();
                    self.pressed_buttons.clear();
                    self.shift_held = false;
                    self.invalidated_holds.all = true;
                }
                ei::seat::Event::Name { name } => {
                    if let Some(data) = self.seats.get_mut(&seat) {
                        data.name = Some(name);
                    }
                }
                ei::seat::Event::Capability { mask, interface } => {
                    if let Some(data) = self.seats.get_mut(&seat) {
                        data.capabilities.insert(interface, mask);
                    }
                }
                ei::seat::Event::Done => {
                    let mut should_flush = false;
                    if let Some(data) = self.seats.get_mut(&seat) {
                        let mut bitmask = 0u64;
                        for iface in
                            ["ei_pointer", "ei_pointer_absolute", "ei_button", "ei_scroll", "ei_keyboard", "ei_text"]
                        {
                            if let Some(&mask) = data.capabilities.get(iface) {
                                bitmask |= mask;
                            }
                        }
                        if bitmask != 0 && seat.is_alive() {
                            seat.bind(bitmask);
                            data.bound = true;
                            should_flush = true;
                        }
                    }
                    if should_flush {
                        self.flush_control()?;
                    }
                }
                ei::seat::Event::Device { device } => {
                    self.devices.insert(device, DeviceData::default());
                }
                _ => {}
            },
            ei::Event::Device(device, ev) => match ev {
                ei::device::Event::Destroyed { serial } => {
                    self.last_serial = serial;
                    if self.pinned_abs_pointer.as_ref() == Some(&device) {
                        self.pinned_abs_pointer = None;
                        if self.setup_complete {
                            self.layout_invalidated = true;
                        }
                    }
                    self.invalidate_holds_for_device(&device);
                    if let Some(removed) = self.devices.remove(&device)
                        && let Some(kbd) = removed.interface::<ei::Keyboard>()
                    {
                        self.keyboards.remove(&kbd);
                    }
                }
                ei::device::Event::Name { name } => {
                    if let Some(data) = self.devices.get_mut(&device) {
                        data.name = Some(name);
                    }
                }
                ei::device::Event::DeviceType { device_type } => {
                    if let Some(data) = self.devices.get_mut(&device) {
                        data.device_type = Some(device_type);
                    }
                }
                ei::device::Event::Dimensions { .. } | ei::device::Event::RegionMappingId { .. } => {}
                ei::device::Event::Region { offset_x, offset_y, width, hight, scale } => {
                    if let Some(data) = self.devices.get_mut(&device) {
                        data.regions.push(DeviceRegion { offset_x, offset_y, width, height: hight, scale });
                    }
                }
                ei::device::Event::Interface { object } => {
                    if let Some(data) = self.devices.get_mut(&device) {
                        data.interfaces.insert(object.interface().to_string(), object);
                    }
                }
                ei::device::Event::Done => {
                    let is_abs_pointer = if let Some(data) = self.devices.get_mut(&device) {
                        data.done = true;
                        data.interface::<ei::PointerAbsolute>().is_some()
                    } else {
                        false
                    };
                    if self.setup_complete && is_abs_pointer {
                        // Compositor added or recreated an absolute pointer device (e.g. monitor
                        // layout hotplug); invalidate cached display-to-region mapping so clicks
                        // cannot land on a different output.
                        self.layout_invalidated = true;
                    }
                    // EIS device v3 requires clients to acknowledge device setup with `ready`
                    // before the server resumes the device.
                    if device.is_alive() && device.version() >= 3 {
                        device.ready();
                        self.flush_control()?;
                    }
                }
                ei::device::Event::Resumed { serial } => {
                    self.last_serial = serial;
                    if let Some(data) = self.devices.get_mut(&device) {
                        data.state = DeviceState::Resumed;
                    }
                }
                ei::device::Event::Paused { serial } => {
                    self.last_serial = serial;
                    self.invalidate_holds_for_device(&device);
                    if let Some(data) = self.devices.get_mut(&device) {
                        data.state = DeviceState::Paused;
                    }
                }
                ei::device::Event::StartEmulating { serial, .. }
                | ei::device::Event::StopEmulating { serial }
                | ei::device::Event::Frame { serial, .. } => {
                    self.last_serial = serial;
                }
                _ => {}
            },
            ei::Event::Keyboard(keyboard, ev) => match ev {
                ei::keyboard::Event::Destroyed { serial } => {
                    self.last_serial = serial;
                    self.keyboards.remove(&keyboard);
                    let removed_keys: Vec<Key> =
                        self.pressed_keys.iter().filter(|(_, (_, kbd, _))| kbd == &keyboard).map(|(&k, _)| k).collect();
                    for k in removed_keys {
                        self.pressed_keys.remove(&k);
                        self.invalidated_holds.keys.push(k);
                    }
                    self.refresh_shift_held();
                }
                ei::keyboard::Event::Keymap { keymap_type, size, keymap } => {
                    if keymap_type != ei::keyboard::KeymapType::Xkb {
                        let reason = format!("unsupported EIS keymap type: {keymap_type:?}");
                        warn!("{reason}; symbolic key injection will be rejected on this keyboard");
                        self.keyboards.insert(keyboard, KeyboardKeymap::Invalid(reason));
                    } else {
                        match parse_xkb_keymap_from_fd(keymap, size) {
                            Ok(parsed) => {
                                self.keyboards.insert(
                                    keyboard,
                                    KeyboardKeymap::Valid(XkbKeyboardState {
                                        keymap: parsed,
                                        depressed: 0,
                                        latched: 0,
                                        locked: 0,
                                        active_group: 0,
                                        injected_shift: false,
                                        shift_release: None,
                                    }),
                                );
                            }
                            Err(err) => {
                                let reason = format!("failed to compile advertised EIS XKB keymap: {err}");
                                warn!("{reason}; symbolic key injection will be rejected on this keyboard");
                                self.keyboards.insert(keyboard, KeyboardKeymap::Invalid(reason));
                            }
                        }
                    }
                }
                ei::keyboard::Event::Modifiers { serial, depressed, locked, latched, group } => {
                    self.last_serial = serial;
                    if let Some(KeyboardKeymap::Valid(state)) = self.keyboards.get_mut(&keyboard) {
                        state.depressed = depressed;
                        state.latched = latched;
                        state.locked = locked;
                        state.active_group = group;
                    }
                }
                ei::keyboard::Event::Key { .. } | _ => {}
            },
            _ => {}
        }
        Ok(())
    }

    fn start_resumed_devices(&mut self) -> Result<(), PlatformError> {
        let to_start: Vec<ei::Device> = self
            .devices
            .iter()
            .filter(|(dev, data)| {
                dev.is_alive()
                    && data.device_type == Some(ei::device::DeviceType::Virtual)
                    && data.done
                    && data.state == DeviceState::Resumed
            })
            .map(|(dev, _)| dev.clone())
            .collect();

        for device in to_start {
            let seq = self.next_sequence();
            device.start_emulating(self.last_serial, seq);
            if let Some(data) = self.devices.get_mut(&device) {
                if data.interface::<ei::Keyboard>().is_some() {
                    // Never wait for a later pause, revocation or hotplug to reverse itself.
                    self.first_keyboard_deadline = None;
                }
                data.state = DeviceState::Emulating;
            }
        }
        Ok(())
    }

    fn prepare_for_input(&mut self, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        guard.check_cancelled()?;
        self.drain_incoming_nonblocking(guard)?;
        self.check_connected()?;
        self.start_resumed_devices()?;
        self.flush_pending(guard)
    }

    fn wait_for_first_keyboard(&mut self, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        while let Some(deadline) = self.first_keyboard_deadline {
            if Instant::now() >= deadline {
                self.first_keyboard_deadline = None;
                break;
            }
            let ready =
                poll_fd_events_cancellable(self.context.as_raw_fd(), libc::POLLIN, deadline, &|| guard.is_cancelled())
                    .map_err(|err| PlatformError::Input(format!("EIS keyboard startup wait failed: {err}")))?;
            (|| !ready || guard.is_cancelled()).check_cancelled()?;
            self.prepare_for_input(guard)?;
        }
        Ok(())
    }

    fn active_device_with<T: ReisInterface>(&self) -> Option<(ei::Device, T, Vec<DeviceRegion>)> {
        self.devices.iter().find_map(|(dev, data)| {
            if !dev.is_alive() || data.state != DeviceState::Emulating {
                return None;
            }
            let iface = data.interface::<T>()?;
            Some((dev.clone(), iface, data.regions.clone()))
        })
    }

    fn active_pinned_abs_pointer(&self) -> Result<(ei::Device, ei::PointerAbsolute, Vec<DeviceRegion>), PlatformError> {
        if self.layout_invalidated {
            return Err(PlatformError::Input(
                "EIS display/pointer layout changed after startup; restart session to re-verify output mapping".into(),
            ));
        }
        if self.abs_pointer_ambiguous {
            return Err(PlatformError::Input(
                "multiple EIS absolute pointer devices match ambiguously; cannot guarantee target output".into(),
            ));
        }
        if self.abs_pointer_unmatched {
            return Err(PlatformError::Input(
                "no EIS absolute pointer device advertises a region covering the selected display".into(),
            ));
        }
        let Some(dev) = self.pinned_abs_pointer.as_ref() else {
            return Err(PlatformError::Input("no active EIS absolute pointer device available".into()));
        };
        let Some(data) = self.devices.get(dev) else {
            return Err(PlatformError::Input("pinned EIS absolute pointer device was removed".into()));
        };
        if !dev.is_alive() || data.state != DeviceState::Emulating {
            return Err(PlatformError::Input("no active EIS absolute pointer device available".into()));
        }
        let Some(ptr_abs) = data.interface::<ei::PointerAbsolute>() else {
            return Err(PlatformError::Input("pinned EIS device no longer exposes PointerAbsolute".into()));
        };
        if !ptr_abs.is_alive() {
            return Err(PlatformError::Input("EIS absolute pointer interface is no longer alive".into()));
        }
        Ok((dev.clone(), ptr_abs, data.regions.clone()))
    }

    fn invalidate_holds_for_device(&mut self, device: &ei::Device) {
        let removed_keys: Vec<Key> =
            self.pressed_keys.iter().filter(|(_, (dev, _, _))| dev == device).map(|(&k, _)| k).collect();
        for k in removed_keys {
            self.pressed_keys.remove(&k);
            self.invalidated_holds.keys.push(k);
        }
        let removed_buttons: Vec<Button> =
            self.pressed_buttons.iter().filter(|(_, (dev, _, _))| dev == device).map(|(&b, _)| b).collect();
        for b in removed_buttons {
            self.pressed_buttons.remove(&b);
            self.invalidated_holds.buttons.push(b);
        }
        self.refresh_shift_held();
    }

    fn refresh_shift_held(&mut self) {
        self.shift_held = self.pressed_keys.keys().any(|k| matches!(k, Key::Shift | Key::LShift | Key::RShift));
    }

    fn resolve_key_for_keyboard(
        &self,
        keyboard: &ei::Keyboard,
        key: Key,
        literal_text: bool,
    ) -> Result<EvdevKey, PlatformError> {
        self.resolve_key_with_modifiers(keyboard, key, literal_text, false)
    }

    fn resolve_key_with_modifiers(
        &self,
        keyboard: &ei::Keyboard,
        key: Key,
        literal_text: bool,
        ignore_shift_echo: bool,
    ) -> Result<EvdevKey, PlatformError> {
        match self.keyboards.get(keyboard) {
            Some(KeyboardKeymap::Valid(kbd_state)) => {
                let keysym = key_to_xkb_keysym(key).ok_or_else(|| {
                    PlatformError::Input(format!(
                        "key {key:?} has no XKB keysym in active layout group {}",
                        kbd_state.active_group
                    ))
                })?;
                lookup_keysym_in_state(kbd_state, keysym, self.shift_held, ignore_shift_echo, literal_text).ok_or_else(
                    || {
                        PlatformError::Input(format!(
                            "key {key:?} is not reachable in active XKB layout group {} with current modifiers",
                            kbd_state.active_group
                        ))
                    },
                )
            }
            Some(KeyboardKeymap::Invalid(reason)) => Err(PlatformError::Input(format!(
                "EIS keyboard keymap is unusable ({reason}); refusing to guess US keycodes"
            ))),
            // Only fall back to the Linux evdev US-QWERTY table when the EIS server provided no keymap.
            None => {
                let mapped = evdev_for_key(key)?;
                if literal_text && self.shift_held && !mapped.needs_shift && !matches!(key, Key::Space | Key::Return) {
                    return Err(PlatformError::Input(format!(
                        "cannot type unshifted character {key:?} literally while Shift is held"
                    )));
                }
                Ok(mapped)
            }
        }
    }

    fn shift_evdev_for_keyboard(&self, keyboard: &ei::Keyboard) -> u32 {
        if let Some(KeyboardKeymap::Valid(kbd_state)) = self.keyboards.get(keyboard)
            && let Some(mapped) =
                lookup_keysym_in_state(kbd_state, xkb::Keysym::new(xkb::keysyms::KEY_Shift_L), false, false, false)
        {
            return mapped.code;
        }
        KEY_LEFTSHIFT
    }

    fn click_key(
        &mut self,
        device: &ei::Device,
        keyboard: &ei::Keyboard,
        key: Key,
        literal_text: bool,
        guard: &dyn InputGuard,
    ) -> Result<(), PlatformError> {
        self.before_step(device, keyboard, guard)?;
        let mapped = self.resolve_key_for_keyboard(keyboard, key, literal_text)?;
        let shift = (mapped.needs_shift && !self.shift_held).then(|| self.shift_evdev_for_keyboard(keyboard));
        guard.check_cancelled()?;
        if let Some(code) = shift {
            self.press_key_frame(device, keyboard, code, true);
            self.flush_input(guard)?;
            let ready = self.before_step(device, keyboard, guard).and_then(|()| {
                if self.resolve_key_with_modifiers(keyboard, key, literal_text, true)? != mapped
                    || self.shift_evdev_for_keyboard(keyboard) != code
                {
                    return Err(PlatformError::Input("EIS key mapping changed while Shift was pressed".into()));
                }
                guard.check_cancelled()
            });
            if let Err(err) = ready {
                if self.transport_failed || self.disconnect.is_some() {
                    return Err(err);
                }
                self.drain_incoming_nonblocking(&|| false)?;
                if self.is_emulating(device, keyboard) {
                    self.release_key_frame(device, keyboard, code, true);
                    self.flush()?;
                }
                return Err(err);
            }
        }
        let is_shift = matches!(key, Key::Shift | Key::LShift | Key::RShift);
        self.press_key_frame(device, keyboard, mapped.code, is_shift);
        self.release_key_frame(device, keyboard, mapped.code, is_shift);
        if let Some(code) = shift {
            self.release_key_frame(device, keyboard, code, true);
        }
        self.flush_input(guard)
    }

    fn active_keyboard(&self) -> Result<(ei::Device, ei::Keyboard), PlatformError> {
        let (device, keyboard, _) = self
            .active_device_with::<ei::Keyboard>()
            .ok_or_else(|| PlatformError::Input("no active EIS keyboard device available".into()))?;
        if !keyboard.is_alive() {
            return Err(PlatformError::Input("EIS keyboard interface is no longer alive".into()));
        }
        Ok((device, keyboard))
    }

    fn press_key(
        &mut self,
        key: Key,
        guard: &dyn InputGuard,
        resolve: impl FnOnce(&Self, &ei::Keyboard) -> Result<EvdevKey, PlatformError>,
    ) -> Result<(), PlatformError> {
        if let Some((rec_dev, rec_kbd, _)) = self.pressed_keys.get(&key)
            && self.is_emulating(rec_dev, rec_kbd)
        {
            // Repeated hold for an already-held key is idempotent and preserves the original
            // `(device, keyboard, evdev_code)` recorded at first press across layout switches.
            return Ok(());
        }

        self.wait_for_first_keyboard(guard)?;
        let (device, keyboard) = self.active_keyboard()?;
        let is_shift_key = matches!(key, Key::Shift | Key::LShift | Key::RShift);
        self.before_step(&device, &keyboard, guard)?;
        let mapped = resolve(self, &keyboard)?;
        if mapped.needs_shift && !self.shift_held {
            return Err(PlatformError::Input(format!(
                "cannot hold shifted key {key:?} directly on Wayland EIS; hold 'shift' separately"
            )));
        }
        guard.check_cancelled()?;
        self.press_key_frame(&device, &keyboard, mapped.code, is_shift_key);
        self.flush_input(guard)?;
        self.pressed_keys.insert(key, (device, keyboard, mapped.code));
        // Clear any stale pause invalidation for this key so a fresh hold created after
        // pause+resume cannot be erased on the next `take_invalidated_holds()`.
        self.invalidated_holds.keys.retain(|&k| k != key);
        if is_shift_key {
            self.shift_held = true;
        }
        Ok(())
    }

    fn press_key_frame(&mut self, device: &ei::Device, keyboard: &ei::Keyboard, code: u32, is_shift: bool) {
        if is_shift && let Some(KeyboardKeymap::Valid(state)) = self.keyboards.get_mut(keyboard) {
            // EIS reports aggregate Shift. Pressing the other Shift need not generate a modifier update.
            state.injected_shift = state.shift_release.is_some() || state.depressed & state.shift_mask() == 0;
        }
        self.emit_key_frame(device, keyboard, code, ei::keyboard::KeyState::Press);
    }

    fn release_key_frame(&mut self, device: &ei::Device, keyboard: &ei::Keyboard, code: u32, is_shift: bool) {
        self.emit_key_frame(device, keyboard, code, ei::keyboard::KeyState::Released);
        if is_shift
            && let Some(KeyboardKeymap::Valid(state)) = self.keyboards.get_mut(keyboard)
            && std::mem::take(&mut state.injected_shift)
        {
            // A Shift-up echo may belong to an older click. Only the latest sync covers
            // every modifier update caused by the releases we have already sent.
            state.shift_release = Some(self.connection.sync(1));
            state.depressed &= !state.shift_mask();
        }
    }

    fn emit_key_frame(&self, device: &ei::Device, keyboard: &ei::Keyboard, code: u32, state: ei::keyboard::KeyState) {
        keyboard.key(code, state);
        device.frame(self.last_serial, monotonic_micros());
    }
}

impl Drop for EisClient {
    fn drop(&mut self) {
        // If the transport failed during an earlier flush, abandon the socket without flushing so
        // unsent buffered input bytes can never be delivered late.
        if self.transport_failed {
            return;
        }
        for (device, data) in &self.devices {
            if device.is_alive() {
                if data.state == DeviceState::Emulating {
                    device.stop_emulating(self.last_serial);
                }
                device.release();
            }
        }
        for seat in self.seats.keys() {
            if seat.is_alive() {
                seat.release();
            }
        }
        if self.connection.is_alive() {
            self.connection.disconnect();
        }
        let _ = self.context.flush();
    }
}

impl InputDriver for EisClient {
    fn move_mouse(&mut self, x: i32, y: i32, coordinate: Coordinate) -> Result<(), PlatformError> {
        self.move_mouse_cancellable(x, y, coordinate, &|| false)
    }

    fn move_mouse_cancellable(
        &mut self,
        x: i32,
        y: i32,
        coordinate: Coordinate,
        guard: &dyn InputGuard,
    ) -> Result<(), PlatformError> {
        self.prepare_for_input(guard)?;
        self.before_input(guard)?;
        match coordinate {
            Coordinate::Abs => {
                let (device, ptr_abs, regions) = self.active_pinned_abs_pointer()?;
                if x < 0 || y < 0 {
                    return Err(PlatformError::Input(format!(
                        "absolute EIS pointer coordinate ({x}, {y}) cannot be negative"
                    )));
                }
                if regions.is_empty() || !regions.iter().any(|r| r.contains_point(x, y)) {
                    return Err(PlatformError::Input(format!(
                        "absolute EIS pointer coordinate ({x}, {y}) is outside all advertised device regions"
                    )));
                }
                ptr_abs.motion_absolute(x as f32, y as f32);
                device.frame(self.last_serial, monotonic_micros());
                self.flush_input(guard)
            }
            Coordinate::Rel => {
                let (device, ptr_rel, _) = self
                    .active_device_with::<ei::Pointer>()
                    .ok_or_else(|| PlatformError::Input("no active EIS relative pointer device available".into()))?;
                if !ptr_rel.is_alive() {
                    return Err(PlatformError::Input("EIS relative pointer interface is no longer alive".into()));
                }
                ptr_rel.motion_relative(x as f32, y as f32);
                device.frame(self.last_serial, monotonic_micros());
                self.flush_input(guard)
            }
        }
    }

    fn location(&self) -> Result<(i32, i32), PlatformError> {
        Err(PlatformError::Input("cursor location readback is unavailable under Wayland EIS".into()))
    }

    fn button(&mut self, button: Button, direction: Direction) -> Result<(), PlatformError> {
        self.button_cancellable(button, direction, &|| false)
    }

    fn button_cancellable(
        &mut self,
        button: Button,
        direction: Direction,
        guard: &dyn InputGuard,
    ) -> Result<(), PlatformError> {
        self.prepare_for_input(guard)?;
        if direction == Direction::Release
            && let Some((rec_dev, rec_btn, rec_code)) = self.pressed_buttons.remove(&button)
        {
            if self.is_emulating(&rec_dev, &rec_btn) {
                rec_btn.button(rec_code, ei::button::ButtonState::Released);
                rec_dev.frame(self.last_serial, monotonic_micros());
                return self.flush();
            }
            return Ok(());
        }

        if direction == Direction::Press
            && let Some((rec_dev, rec_btn, _)) = self.pressed_buttons.get(&button)
            && self.is_emulating(rec_dev, rec_btn)
        {
            return Ok(());
        }

        if direction != Direction::Release {
            self.before_input(guard)?;
        }
        let code = evdev_button_code(button)?;
        let (device, btn_iface, _) = self
            .active_device_with::<ei::Button>()
            .ok_or_else(|| PlatformError::Input("no active EIS button device available".into()))?;
        if !btn_iface.is_alive() {
            return Err(PlatformError::Input("EIS button interface is no longer alive".into()));
        }

        match direction {
            Direction::Press => {
                btn_iface.button(code, ei::button::ButtonState::Press);
                device.frame(self.last_serial, monotonic_micros());
                self.flush_input(guard)?;
                self.pressed_buttons.insert(button, (device, btn_iface, code));
                // Clear any stale pause invalidation for this button so a fresh hold created
                // after a pause+resume cannot be erased on the next `take_invalidated_holds()`.
                self.invalidated_holds.buttons.retain(|&b| b != button);
                Ok(())
            }
            Direction::Release => {
                btn_iface.button(code, ei::button::ButtonState::Released);
                device.frame(self.last_serial, monotonic_micros());
                self.flush()
            }
            Direction::Click => {
                btn_iface.button(code, ei::button::ButtonState::Press);
                device.frame(self.last_serial, monotonic_micros());
                btn_iface.button(code, ei::button::ButtonState::Released);
                device.frame(self.last_serial, monotonic_micros());
                self.flush_input(guard)
            }
        }
    }

    fn scroll(&mut self, length: i32, axis: Axis) -> Result<(), PlatformError> {
        self.scroll_cancellable(length, axis, &|| false)
    }

    fn scroll_cancellable(&mut self, length: i32, axis: Axis, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        guard.check_cancelled()?;
        if length == 0 {
            return Ok(());
        }
        self.prepare_for_input(guard)?;
        let (device, scroll_iface, _) = self
            .active_device_with::<ei::Scroll>()
            .ok_or_else(|| PlatformError::Input("no active EIS scroll device available".into()))?;
        if !scroll_iface.is_alive() {
            return Err(PlatformError::Input("EIS scroll interface is no longer alive".into()));
        }
        // EIS `scroll_discrete` uses 120 units per wheel click (+y = down, +x = right).
        let delta_120 = length.signum() * 120;
        let (dx, dy) = match axis {
            Axis::Horizontal => (delta_120, 0),
            Axis::Vertical => (0, delta_120),
        };
        for _ in 0..length.unsigned_abs() {
            self.before_step(&device, &scroll_iface, guard)?;
            scroll_iface.scroll_discrete(dx, dy);
            device.frame(self.last_serial, monotonic_micros());
            self.flush_input(guard)?;
        }
        Ok(())
    }

    fn validate_text(&self, text: &str) -> Result<(), PlatformError> {
        self.validate_text_cancellable(text, &|| false)
    }

    fn validate_text_cancellable(&self, text: &str, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        guard.check_cancelled()?;
        if text.contains('\0') {
            return Err(PlatformError::Input("text command cannot contain NUL bytes".into()));
        }
        if self.active_device_with::<ei::Text>().is_some_and(|(_, t, _)| t.is_alive()) {
            return Ok(());
        }
        if let Some((_, keyboard, _)) = self.active_device_with::<ei::Keyboard>() {
            for ch in text.chars() {
                guard.check_cancelled()?;
                let key = char_to_enigo_key(ch);
                self.resolve_key_for_keyboard(&keyboard, key, true)?;
            }
        }
        Ok(())
    }

    fn text(&mut self, text: &str) -> Result<(), PlatformError> {
        self.text_cancellable(text, &|| false)
    }

    fn text_cancellable(&mut self, text: &str, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        guard.check_cancelled()?;
        if text.is_empty() {
            return Ok(());
        }
        if text.contains('\0') {
            return Err(PlatformError::Input("text command cannot contain NUL bytes".into()));
        }
        self.prepare_for_input(guard)?;

        if let Some((device, text_iface, _)) = self.active_device_with::<ei::Text>()
            && text_iface.is_alive()
        {
            self.before_step(&device, &text_iface, guard)?;
            text_iface.utf8(text);
            device.frame(self.last_serial, monotonic_micros());
            return self.flush_input(guard);
        }

        let (device, keyboard, _) = self
            .active_device_with::<ei::Keyboard>()
            .ok_or_else(|| PlatformError::Input("no active EIS keyboard or text device available".into()))?;
        if !keyboard.is_alive() {
            return Err(PlatformError::Input("EIS keyboard interface is no longer alive".into()));
        }

        // Validate every character upfront so an unmappable character never types a partial prefix.
        for ch in text.chars() {
            guard.check_cancelled()?;
            self.resolve_key_for_keyboard(&keyboard, char_to_enigo_key(ch), true)?;
        }
        for ch in text.chars() {
            self.click_key(&device, &keyboard, char_to_enigo_key(ch), true, guard)?;
        }
        Ok(())
    }

    fn key(&mut self, key: Key, direction: Direction) -> Result<(), PlatformError> {
        self.key_cancellable(key, direction, &|| false)
    }

    fn key_cancellable(&mut self, key: Key, direction: Direction, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        self.prepare_for_input(guard)?;
        let is_shift_key = matches!(key, Key::Shift | Key::LShift | Key::RShift);

        // Release must emit the exact `(device, keyboard, evdev_code)` recorded at press time so a
        // mid-hold XKB layout switch cannot release the wrong physical keycode.
        if direction == Direction::Release
            && let Some((rec_dev, rec_kbd, rec_code)) = self.pressed_keys.remove(&key)
        {
            if self.is_emulating(&rec_dev, &rec_kbd) {
                self.release_key_frame(&rec_dev, &rec_kbd, rec_code, is_shift_key);
                self.flush()?;
            }
            if is_shift_key {
                self.shift_held = false;
            }
            return Ok(());
        }

        match direction {
            Direction::Press => {
                self.press_key(key, guard, |client, keyboard| client.resolve_key_for_keyboard(keyboard, key, false))
            }
            Direction::Release => {
                let (device, keyboard) = self.active_keyboard()?;
                let mapped = self.resolve_key_for_keyboard(&keyboard, key, false)?;
                self.release_key_frame(&device, &keyboard, mapped.code, is_shift_key);
                self.flush()?;
                if is_shift_key {
                    self.shift_held = false;
                }
                Ok(())
            }
            Direction::Click => {
                self.wait_for_first_keyboard(guard)?;
                let (device, keyboard) = self.active_keyboard()?;
                self.click_key(&device, &keyboard, key, false, guard)?;
                if is_shift_key {
                    self.shift_held = false;
                }
                Ok(())
            }
        }
    }

    fn keys_follow_layout(&self) -> bool {
        self.active_device_with::<ei::Keyboard>().is_some_and(|(_, keyboard, _)| self.keyboards.contains_key(&keyboard))
    }

    fn supports_split_key_click(&self, key: Key) -> bool {
        let Some((_, keyboard, _)) = self.active_device_with::<ei::Keyboard>() else {
            return true;
        };
        match self.resolve_key_for_keyboard(&keyboard, key, false) {
            Ok(mapped) => !mapped.needs_shift,
            Err(_) => true,
        }
    }

    fn supports_native_relative_move(&self) -> bool {
        true
    }

    fn take_invalidated_holds(&mut self) -> InvalidatedHolds {
        let _ = self.drain_incoming_nonblocking(&|| false);
        std::mem::take(&mut self.invalidated_holds)
    }
}

fn char_to_enigo_key(ch: char) -> Key {
    match ch {
        '\n' | '\r' => Key::Return,
        '\t' => Key::Tab,
        ' ' => Key::Space,
        other => Key::Unicode(other),
    }
}

pub(crate) struct PortalConnectError {
    pub(crate) error: PlatformError,
    /// `true` only when the portal backend definitively lacks EIS support (e.g. `UnknownMethod`
    /// / `RequiresVersion` / `NotSupported`), never when the user denied or cancelled consent.
    pub(crate) unsupported_eis: bool,
}

/// Top-level Wayland Portal + EIS driver.
///
/// Field declaration order is load-bearing: `eis` drops before `portal` so EIS sends
/// `stop_emulating` + `disconnect` before the XDG Desktop Portal `RemoteDesktop` session closes.
/// On terminal EIS transport failure, both fields are dropped immediately so the compositor closes
/// the virtual devices and releases any held keys or buttons right away.
pub(crate) struct PortalEisDriver {
    eis: Option<EisClient>,
    portal: Option<PortalSessionGuard>,
    just_torn_down: bool,
}

impl PortalEisDriver {
    pub(crate) fn connect(
        expected_display: DisplayInfo,
        shutdown_flag: Arc<AtomicBool>,
    ) -> Result<Self, PortalConnectError> {
        if shutdown_flag.load(Ordering::Acquire) {
            return Err(PortalConnectError {
                error: PlatformError::Input("Wayland Portal/EIS connection cancelled during shutdown".into()),
                unsupported_eis: false,
            });
        }

        // Try direct `$LIBEI_SOCKET` with a bounded connect timeout; if it is stale or
        // unreachable, log and fall through to XDG Desktop Portal instead of disabling input.
        if let Some(path) = resolve_libei_socket_path(
            std::env::var_os("LIBEI_SOCKET").as_deref(),
            std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
        ) {
            match connect_unix_stream_with_timeout(&path, EIS_SETUP_TIMEOUT) {
                Ok(stream) => {
                    return Self::from_stream(stream, expected_display, None, crate::list_displays_detailed)
                        .map_err(|error| PortalConnectError { error, unsupported_eis: false });
                }
                Err(err) => {
                    warn!(
                        "$LIBEI_SOCKET ({}) could not be reached ({err}); falling back to XDG Desktop Portal",
                        path.display()
                    );
                }
            }
        }

        let runtime = tokio::runtime::Builder::new_current_thread().enable_io().enable_time().build().map_err(|e| {
            PortalConnectError {
                error: PlatformError::Input(format!("failed to build Portal/EIS runtime: {e}")),
                unsupported_eis: false,
            }
        })?;

        let (fd, session) = runtime.block_on(open_portal_eis_session(shutdown_flag))?;
        let stream = UnixStream::from(fd);
        let guard = PortalSessionGuard { runtime, session };
        Self::from_stream(stream, expected_display, Some(guard), crate::list_displays_detailed)
            .map_err(|error| PortalConnectError { error, unsupported_eis: false })
    }

    fn from_stream(
        stream: UnixStream,
        expected_display: DisplayInfo,
        portal: Option<PortalSessionGuard>,
        discover: impl FnOnce() -> Result<crate::DisplayDiscovery, PlatformError>,
    ) -> Result<Self, PlatformError> {
        let eis = EisClient::from_stream(stream, expected_display, EIS_SETUP_TIMEOUT)?;
        discover()?.check_input_display(
            &eis.expected_display,
            crate::InputBackendKind::LinuxWaylandPortal,
            crate::DisplayCoordinateSpace::Logical,
        )?;
        Ok(Self { eis: Some(eis), portal, just_torn_down: false })
    }

    fn eis_ref(&self) -> Result<&EisClient, PlatformError> {
        self.eis.as_ref().ok_or_else(|| {
            PlatformError::Input(
                "Wayland Portal/EIS transport was closed after an earlier I/O failure; restart session".into(),
            )
        })
    }

    fn eis_mut(&mut self) -> Result<&mut EisClient, PlatformError> {
        self.eis.as_mut().ok_or_else(|| {
            PlatformError::Input(
                "Wayland Portal/EIS transport was closed after an earlier I/O failure; restart session".into(),
            )
        })
    }

    fn teardown_if_transport_failed(&mut self) {
        if self.eis.as_ref().is_some_and(EisClient::is_transport_failed) {
            // Drop EIS first (closing the socket without flushing stale buffered bytes), then
            // close the portal session immediately so compositor-side holds are neutralized now.
            self.eis = None;
            self.portal = None;
            self.just_torn_down = true;
        }
    }
}

impl InputDriver for PortalEisDriver {
    fn move_mouse(&mut self, x: i32, y: i32, coordinate: Coordinate) -> Result<(), PlatformError> {
        self.move_mouse_cancellable(x, y, coordinate, &|| false)
    }

    fn move_mouse_cancellable(
        &mut self,
        x: i32,
        y: i32,
        coordinate: Coordinate,
        guard: &dyn InputGuard,
    ) -> Result<(), PlatformError> {
        let res = self.eis_mut()?.move_mouse_cancellable(x, y, coordinate, guard);
        self.teardown_if_transport_failed();
        res
    }

    fn location(&self) -> Result<(i32, i32), PlatformError> {
        self.eis_ref()?.location()
    }

    fn button(&mut self, button: Button, direction: Direction) -> Result<(), PlatformError> {
        self.button_cancellable(button, direction, &|| false)
    }

    fn button_cancellable(
        &mut self,
        button: Button,
        direction: Direction,
        guard: &dyn InputGuard,
    ) -> Result<(), PlatformError> {
        let res = self.eis_mut()?.button_cancellable(button, direction, guard);
        self.teardown_if_transport_failed();
        res
    }

    fn scroll(&mut self, length: i32, axis: Axis) -> Result<(), PlatformError> {
        self.scroll_cancellable(length, axis, &|| false)
    }

    fn scroll_cancellable(&mut self, length: i32, axis: Axis, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        let res = self.eis_mut()?.scroll_cancellable(length, axis, guard);
        self.teardown_if_transport_failed();
        res
    }

    fn validate_text(&self, text: &str) -> Result<(), PlatformError> {
        self.validate_text_cancellable(text, &|| false)
    }

    fn validate_text_cancellable(&self, text: &str, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        self.eis_ref()?.validate_text_cancellable(text, guard)
    }

    fn text(&mut self, text: &str) -> Result<(), PlatformError> {
        self.text_cancellable(text, &|| false)
    }

    fn text_cancellable(&mut self, text: &str, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        let res = self.eis_mut()?.text_cancellable(text, guard);
        self.teardown_if_transport_failed();
        res
    }

    fn key(&mut self, key: Key, direction: Direction) -> Result<(), PlatformError> {
        self.key_cancellable(key, direction, &|| false)
    }

    fn key_cancellable(&mut self, key: Key, direction: Direction, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        let res = self.eis_mut()?.key_cancellable(key, direction, guard);
        self.teardown_if_transport_failed();
        res
    }

    fn keys_follow_layout(&self) -> bool {
        self.eis.as_ref().is_some_and(|e| e.keys_follow_layout())
    }

    fn supports_split_key_click(&self, key: Key) -> bool {
        self.eis.as_ref().is_none_or(|e| e.supports_split_key_click(key))
    }

    fn supports_native_relative_move(&self) -> bool {
        true
    }

    fn take_invalidated_holds(&mut self) -> InvalidatedHolds {
        let mut invalidated = self.eis.as_mut().map(InputDriver::take_invalidated_holds).unwrap_or_default();
        self.teardown_if_transport_failed();
        if std::mem::take(&mut self.just_torn_down) {
            invalidated.all = true;
        }
        invalidated
    }
}

async fn wait_for_shutdown(shutdown_flag: &AtomicBool) {
    let mut interval = tokio::time::interval(Duration::from_millis(50));
    loop {
        interval.tick().await;
        if shutdown_flag.load(Ordering::Acquire) {
            return;
        }
    }
}

fn is_zbus_unsupported_error(err: &ashpd::zbus::Error) -> bool {
    match err {
        ashpd::zbus::Error::MethodError(name, _, _) => matches!(
            name.as_str(),
            "org.freedesktop.DBus.Error.UnknownMethod"
                | "org.freedesktop.DBus.Error.UnknownInterface"
                | "org.freedesktop.DBus.Error.ServiceUnknown"
                | "org.freedesktop.DBus.Error.NotSupported"
        ),
        ashpd::zbus::Error::FDO(fdo) => matches!(
            fdo.as_ref(),
            ashpd::zbus::fdo::Error::UnknownMethod(_)
                | ashpd::zbus::fdo::Error::UnknownInterface(_)
                | ashpd::zbus::fdo::Error::ServiceUnknown(_)
                | ashpd::zbus::fdo::Error::NotSupported(_)
        ),
        _ => false,
    }
}

fn is_portal_eis_unsupported_error(err: &ashpd::Error) -> bool {
    match err {
        ashpd::Error::RequiresVersion(_, _) | ashpd::Error::PortalNotFound(_) => true,
        ashpd::Error::Zbus(z) => is_zbus_unsupported_error(z),
        ashpd::Error::Portal(ashpd::PortalError::ZBus(z)) => is_zbus_unsupported_error(z),
        // Explicit user denial or authorization failures must NEVER silently fall back to ydotool.
        ashpd::Error::Portal(ashpd::PortalError::NotAllowed(_) | ashpd::PortalError::Cancelled(_))
        | ashpd::Error::Response(_) => false,
        _ => false,
    }
}

async fn open_portal_eis_session(
    shutdown_flag: Arc<AtomicBool>,
) -> Result<(OwnedFd, Session<RemoteDesktop>), PortalConnectError> {
    let mut created_session: Option<Session<RemoteDesktop>> = None;

    let negotiate = async {
        let conn = ashpd::zbus::Connection::session().await.map_err(|e| PortalConnectError {
            error: PlatformError::Input(format!("failed to connect to session D-Bus for RemoteDesktop portal: {e}")),
            unsupported_eis: true,
        })?;
        let proxy = RemoteDesktop::with_connection(conn).await.map_err(|e| PortalConnectError {
            unsupported_eis: is_portal_eis_unsupported_error(&e),
            error: PlatformError::Input(format!("XDG Desktop Portal RemoteDesktop unavailable: {e}")),
        })?;

        if proxy.version() < 2 {
            return Err(PortalConnectError {
                error: PlatformError::Input(format!(
                    "XDG Desktop Portal RemoteDesktop v{} does not support ConnectToEIS (requires v2+)",
                    proxy.version()
                )),
                unsupported_eis: true,
            });
        }

        let session = proxy.create_session(CreateSessionOptions::default()).await.map_err(|e| PortalConnectError {
            unsupported_eis: is_portal_eis_unsupported_error(&e),
            error: PlatformError::Input(format!("RemoteDesktop CreateSession failed: {e}")),
        })?;
        created_session = Some(session);
        let session_ref = created_session.as_ref().expect("just set");

        proxy
            .select_devices(
                session_ref,
                SelectDevicesOptions::default()
                    .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
                    .set_persist_mode(PersistMode::Application),
            )
            .await
            .map_err(|e| PortalConnectError {
                unsupported_eis: is_portal_eis_unsupported_error(&e),
                error: PlatformError::Input(format!("RemoteDesktop SelectDevices failed: {e}")),
            })?
            .response()
            .map_err(|e| PortalConnectError {
                unsupported_eis: false,
                error: PlatformError::Input(format!("RemoteDesktop SelectDevices rejected: {e}")),
            })?;

        let started = proxy
            .start(session_ref, None, StartOptions::default())
            .await
            .map_err(|e| PortalConnectError {
                unsupported_eis: is_portal_eis_unsupported_error(&e),
                error: PlatformError::Input(format!("RemoteDesktop Start failed: {e}")),
            })?
            .response()
            .map_err(|e| PortalConnectError {
                // Explicit user denial or cancellation MUST NOT silently fall back to ydotool.
                unsupported_eis: false,
                error: PlatformError::Input(format!("RemoteDesktop Start denied or cancelled: {e}")),
            })?;

        if started.devices().is_empty() {
            return Err(PortalConnectError {
                error: PlatformError::Input("RemoteDesktop portal granted no input devices".into()),
                unsupported_eis: false,
            });
        }

        let fd = proxy.connect_to_eis(session_ref, ConnectToEISOptions::default()).await.map_err(|e| {
            PortalConnectError {
                unsupported_eis: is_portal_eis_unsupported_error(&e),
                error: PlatformError::Input(format!("RemoteDesktop ConnectToEIS failed: {e}")),
            }
        })?;
        Ok(fd)
    };

    let result = tokio::select! {
        biased;
        _ = wait_for_shutdown(&shutdown_flag) => {
            Err(PortalConnectError {
                error: PlatformError::Input("RemoteDesktop portal negotiation cancelled during shutdown".into()),
                unsupported_eis: false,
            })
        }
        timed = tokio::time::timeout(PORTAL_CONNECT_TIMEOUT, negotiate) => {
            match timed {
                Ok(inner) => inner,
                Err(_) => Err(PortalConnectError {
                    error: PlatformError::Input(format!(
                        "RemoteDesktop portal negotiation timed out after {}s",
                        PORTAL_CONNECT_TIMEOUT.as_secs()
                    )),
                    unsupported_eis: false,
                }),
            }
        }
    };

    match result {
        Ok(fd) => {
            let session = created_session.expect("session created before ConnectToEIS");
            Ok((fd, session))
        }
        Err(err) => {
            if let Some(session) = created_session {
                let _ = tokio::time::timeout(PORTAL_CLOSE_TIMEOUT, session.close()).await;
            }
            Err(err)
        }
    }
}

fn handshake_with_deadline(
    context: &ei::Context,
    client_name: &str,
    deadline: Instant,
) -> Result<HandshakeResp, PlatformError> {
    let mut handshaker = EiHandshaker::new(client_name, ei::handshake::ContextType::Sender);
    loop {
        loop {
            // `reis::ei::Context::read()` returns `Ok(0)` on `EAGAIN`/`EWOULDBLOCK` and
            // `Err(ErrorKind::UnexpectedEof)` on actual EOF.
            match context.read() {
                Ok(0) => break,
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                    return Err(PlatformError::Input("EIS server closed connection during handshake".into()));
                }
                Err(err) => {
                    return Err(PlatformError::Input(format!("EIS handshake read failed: {err}")));
                }
            }
            while let Some(result) = context.pending_event() {
                let event = match result {
                    PendingRequestResult::Request(ev) => ev,
                    PendingRequestResult::ParseError(err) => {
                        return Err(PlatformError::Input(format!("EIS handshake parse error: {err}")));
                    }
                    PendingRequestResult::InvalidObject(id) => {
                        return Err(PlatformError::Input(format!("EIS handshake invalid object {id}")));
                    }
                };
                if let Some(resp) = handshaker
                    .handle_event(event)
                    .map_err(|e| PlatformError::Input(format!("EIS handshake failed: {e}")))?
                {
                    context.flush().map_err(|e| PlatformError::Input(format!("EIS handshake flush failed: {e}")))?;
                    return Ok(resp);
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(PlatformError::Input("timed out waiting for EIS handshake".into()));
        }
        poll_fd_events(context.as_raw_fd(), libc::POLLIN, deadline)?;
    }
}

fn poll_fd_events(raw_fd: i32, events: libc::c_short, deadline: Instant) -> Result<(), PlatformError> {
    poll_fd_events_cancellable(raw_fd, events, deadline, &|| false)
        .map(|_| ())
        .map_err(|err| PlatformError::Input(format!("EIS socket wait failed: {err}")))
}

fn poll_fd_events_cancellable(
    raw_fd: i32,
    events: libc::c_short,
    deadline: Instant,
    is_cancelled: &dyn Fn() -> bool,
) -> io::Result<bool> {
    loop {
        if is_cancelled() {
            return Ok(false);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "EIS I/O timed out"));
        }
        let timeout_ms = remaining.as_millis().clamp(1, 10) as i32;
        let mut pfd = libc::pollfd { fd: raw_fd, events, revents: 0 };
        // SAFETY: `pfd` points to a single initialized `pollfd` struct for the duration of `poll`.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc > 0 {
            return Ok(true);
        }
        if rc == 0 {
            continue;
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

fn monotonic_micros() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid mutable `libc::timespec`.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts) };
    if rc != 0 || ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return 0;
    }
    (ts.tv_sec as u64).saturating_mul(1_000_000).saturating_add((ts.tv_nsec as u64) / 1_000)
}

fn parse_xkb_keymap_from_fd(fd: OwnedFd, size: u32) -> Result<xkb::Keymap, PlatformError> {
    let expected = usize::try_from(size).unwrap_or(usize::MAX);
    if expected == 0 || expected > MAX_KEYMAP_BYTES {
        return Err(PlatformError::Input(format!("invalid EIS keymap size: {size} bytes")));
    }
    let mut file = File::from(fd);
    let _ = file.seek(SeekFrom::Start(0));
    let mut buf = Vec::with_capacity(expected.min(64 * 1024));
    file.take(expected as u64)
        .read_to_end(&mut buf)
        .map_err(|e| PlatformError::Input(format!("failed reading EIS keymap fd: {e}")))?;
    while buf.last() == Some(&0) {
        buf.pop();
    }
    let text =
        String::from_utf8(buf).map_err(|e| PlatformError::Input(format!("EIS keymap is not valid UTF-8: {e}")))?;
    let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    xkb::Keymap::new_from_string(&ctx, text, xkb::KEYMAP_FORMAT_TEXT_V1, xkb::KEYMAP_COMPILE_NO_FLAGS)
        .ok_or_else(|| PlatformError::Input("libxkbcommon failed to compile EIS keymap".into()))
}

fn key_to_xkb_keysym(key: Key) -> Option<xkb::Keysym> {
    use xkb::keysyms;
    let raw = match key {
        Key::Return => keysyms::KEY_Return,
        Key::Tab => keysyms::KEY_Tab,
        Key::Space => keysyms::KEY_space,
        Key::Backspace => keysyms::KEY_BackSpace,
        Key::Delete => keysyms::KEY_Delete,
        Key::Escape => keysyms::KEY_Escape,
        Key::UpArrow => keysyms::KEY_Up,
        Key::DownArrow => keysyms::KEY_Down,
        Key::LeftArrow => keysyms::KEY_Left,
        Key::RightArrow => keysyms::KEY_Right,
        Key::Home => keysyms::KEY_Home,
        Key::End => keysyms::KEY_End,
        Key::PageUp => keysyms::KEY_Page_Up,
        Key::PageDown => keysyms::KEY_Page_Down,
        Key::Insert => keysyms::KEY_Insert,
        Key::CapsLock => keysyms::KEY_Caps_Lock,
        Key::PrintScr => keysyms::KEY_Print,
        Key::LMenu => keysyms::KEY_Menu,
        Key::Shift | Key::LShift => keysyms::KEY_Shift_L,
        Key::RShift => keysyms::KEY_Shift_R,
        Key::Control | Key::LControl => keysyms::KEY_Control_L,
        Key::RControl => keysyms::KEY_Control_R,
        Key::Alt | Key::Option => keysyms::KEY_Alt_L,
        Key::Meta => keysyms::KEY_Super_L,
        Key::F1 => keysyms::KEY_F1,
        Key::F2 => keysyms::KEY_F2,
        Key::F3 => keysyms::KEY_F3,
        Key::F4 => keysyms::KEY_F4,
        Key::F5 => keysyms::KEY_F5,
        Key::F6 => keysyms::KEY_F6,
        Key::F7 => keysyms::KEY_F7,
        Key::F8 => keysyms::KEY_F8,
        Key::F9 => keysyms::KEY_F9,
        Key::F10 => keysyms::KEY_F10,
        Key::F11 => keysyms::KEY_F11,
        Key::F12 => keysyms::KEY_F12,
        Key::Unicode(ch) => {
            let sym = xkb::utf32_to_keysym(ch as u32);
            return (sym.raw() != keysyms::KEY_NoSymbol).then_some(sym);
        }
        _ => return None,
    };
    Some(xkb::Keysym::new(raw))
}

fn lookup_keysym_in_state(
    state: &XkbKeyboardState,
    target: xkb::Keysym,
    self_shift_held: bool,
    ignore_shift_echo: bool,
    literal_text: bool,
) -> Option<EvdevKey> {
    let keymap = &state.keymap;
    let num_layouts = keymap.num_layouts();
    let group = if num_layouts == 0 { 0 } else { state.active_group % num_layouts };
    let shift_mask = state.shift_mask();

    // Synchronize Shift deterministically regardless of when the compositor echoes `Modifiers`:
    // - If we just released Shift and the compositor has not echoed Shift=0 yet, strip the stale
    //   `shift_mask` so an immediate `type A` still wraps with Shift rather than emitting `a`.
    // - For literal text (`type`), if we hold Shift, include `shift_mask` so unshifted chars like
    //   `'a'` are rejected rather than emitted as `'A'`, while `'A'` succeeds without double-shift.
    // - For key/hotkey chords (`key`), strip our own held `shift_mask` so `hotkey shift+a` and
    //   `hotkey ctrl+shift+plus` resolve consistently whether or not `Modifiers` arrived first.
    let eff_depressed = if shift_mask == 0 {
        state.depressed
    } else if self_shift_held {
        if literal_text { state.depressed | shift_mask } else { state.depressed & !shift_mask }
    } else if ignore_shift_echo || state.shift_release.is_some() {
        state.depressed & !shift_mask
    } else {
        state.depressed
    };

    let min = keymap.min_keycode().raw();
    let max = keymap.max_keycode().raw();

    // Pass 1: resolve against the effective XKB state (depressed, latched, locked, group).
    let mut xkb_state = xkb::State::new(keymap);
    xkb_state.update_mask(eff_depressed, state.latched, state.locked, 0, 0, group);
    for raw_kc in min..=max {
        let kc = xkb::Keycode::new(raw_kc);
        if xkb_state.key_get_one_sym(kc) == target
            && let Some(evdev_code) = raw_kc.checked_sub(8)
        {
            return Some(EvdevKey { code: evdev_code, needs_shift: false });
        }
    }

    // Pass 2: resolve with Shift depressed on top of the effective state (e.g. typing uppercase
    // normally or typing lowercase while CapsLock is locked).
    if shift_mask != 0 && (eff_depressed & shift_mask) == 0 {
        xkb_state.update_mask(eff_depressed | shift_mask, state.latched, state.locked, 0, 0, group);
        for raw_kc in min..=max {
            let kc = xkb::Keycode::new(raw_kc);
            if xkb_state.key_get_one_sym(kc) == target
                && let Some(evdev_code) = raw_kc.checked_sub(8)
            {
                return Some(EvdevKey { code: evdev_code, needs_shift: true });
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};

    use opendyv_protocol::{CommandBody, CommandKind, CommandPoint, parse_dsl_line};
    use reis::eis;
    use reis::enumflags2::BitFlags;
    use reis::handshake::EisHandshaker;
    use reis::request::{DeviceCapability, EisRequest, EisRequestConverter};

    use super::*;
    use crate::display::DisplayInfo;
    use crate::input::{CoordMode, DesktopCommandExecutor, DriverFactory, ExecutorConfig, InputBackendKind};
    use crate::linux_evdev::{
        BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, KEY_A, KEY_DELETE, KEY_ENTER, KEY_EQUAL, KEY_LEFTALT, KEY_LEFTCTRL,
        KEY_LEFTSHIFT, KEY_TAB,
    };
    use crate::overlay::OverlayState;

    // Two-group test keymap:
    // - Group 0 ("us"): key 38 (evdev 30)=a/A, 39 (evdev 31)=s/S, 40 (evdev 32)=z/Z, 41 (evdev 33)=y/Y, 21 (evdev 13)=equal/plus
    // - Group 1 ("de-like"): swaps `y` onto key 40 (evdev 32) and `z` onto key 41 (evdev 33)
    // - Key 42 (evdev 34) puts `@` on Level 3 (AltGr / Mod5) only, simulating French AZERTY `@`!
    const MULTI_GROUP_XKB_KEYMAP: &str = r#"xkb_keymap {
xkb_keycodes "test" {
    minimum = 8;
    maximum = 255;
    <AE12> = 21;
    <LCTL> = 37;
    <AC01> = 38;
    <AC02> = 39;
    <AC03> = 40;
    <AC04> = 41;
    <AC05> = 42;
    <LFSH> = 50;
    <DELE> = 119;
};
xkb_types "test" {
    type "ALPHABETIC" {
        modifiers = Shift + Lock;
        map[Shift] = Level2;
        map[Lock] = Level2;
        level_name[Level1] = "Base";
        level_name[Level2] = "Caps";
    };
    type "TWO_LEVEL" {
        modifiers = Shift;
        map[Shift] = Level2;
        level_name[Level1] = "Base";
        level_name[Level2] = "Shift";
    };
    type "THREE_LEVEL" {
        modifiers = Shift + Mod5;
        map[Shift] = Level2;
        map[Mod5] = Level3;
        level_name[Level1] = "Base";
        level_name[Level2] = "Shift";
        level_name[Level3] = "AltGr";
    };
    type "ONE_LEVEL" {
        modifiers = none;
        level_name[Level1] = "Any";
    };
};
xkb_compatibility "test" {
    interpret.useModMapMods = AnyLevel;
    interpret.repeat = False;
    interpret Shift_L { action = SetMods(modifiers=Shift); };
    interpret Control_L { action = SetMods(modifiers=Control); };
};
xkb_symbols "test" {
    name[group1] = "US";
    name[group2] = "DE";
    key <AE12> { type="TWO_LEVEL", [ equal, plus ] };
    key <LCTL> { type="ONE_LEVEL", [ Control_L ] };
    key <AC01> { type="ALPHABETIC", [ a, A ] };
    key <AC02> { type="TWO_LEVEL", [ s, S ] };
    key <AC03> {
        type[group1]="TWO_LEVEL", symbols[group1]=[ z, Z ],
        type[group2]="TWO_LEVEL", symbols[group2]=[ y, Y ]
    };
    key <AC04> {
        type[group1]="TWO_LEVEL", symbols[group1]=[ y, Y ],
        type[group2]="TWO_LEVEL", symbols[group2]=[ z, Z ]
    };
    key <AC05> { type="THREE_LEVEL", [ agrave, 0, at ] };
    key <LFSH> { type="ONE_LEVEL", [ Shift_L ] };
    key <DELE> { type="ONE_LEVEL", [ Delete ] };
    modifier_map Shift { <LFSH> };
    modifier_map Control { <LCTL> };
};
};
"#;

    #[derive(Debug, Clone, PartialEq)]
    enum RecordedEisEvent {
        DeviceReady,
        StartEmulating,
        StopEmulating,
        Disconnect,
        MotionAbs(f32, f32),
        MotionRel(f32, f32),
        Button(u32, bool),
        ScrollDiscrete(i32, i32),
        Key(u32, bool),
        TextUtf8(String),
    }

    enum ServerAction {
        BlockReads(mpsc::Sender<()>, mpsc::Receiver<()>),
        Barrier(mpsc::Sender<()>),
        PauseAll,
        PauseKeyboardOnly,
        AddAndPauseSecondaryButtonPointer,
        ResumeAll,
        SetKeyboardModifiers { depressed: u32, latched: u32, locked: u32, group: u32 },
        ReplaceAbsPointer((u32, u32, u32, u32)),
        Disconnect(&'static str),
    }

    #[derive(Clone, Copy)]
    enum MockKeymap {
        None,
        Valid,
        InvalidSyntax,
    }

    struct MockEisServer {
        events: Arc<Mutex<Vec<RecordedEisEvent>>>,
        actions_tx: mpsc::Sender<ServerAction>,
        join: Option<JoinHandle<()>>,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum StartupDelay {
        None,
        Seat,
        Bind,
        NoKeyboardResume,
    }

    impl MockEisServer {
        fn spawn(with_text_iface: bool, with_keymap: bool, regions: Vec<(u32, u32, u32, u32)>) -> (UnixStream, Self) {
            let keymap = if with_keymap { MockKeymap::Valid } else { MockKeymap::None };
            let ptr_regions = regions.into_iter().map(Some).collect();
            Self::spawn_custom(with_text_iface, keymap, ptr_regions)
        }

        fn spawn_custom(
            with_text_iface: bool,
            keymap_mode: MockKeymap,
            pointer_regions: Vec<Option<(u32, u32, u32, u32)>>,
        ) -> (UnixStream, Self) {
            Self::spawn_with_delay(with_text_iface, keymap_mode, pointer_regions, StartupDelay::None)
        }

        fn spawn_with_delay(
            with_text_iface: bool,
            keymap_mode: MockKeymap,
            pointer_regions: Vec<Option<(u32, u32, u32, u32)>>,
            delay: StartupDelay,
        ) -> (UnixStream, Self) {
            let (client_stream, server_stream) = UnixStream::pair().unwrap();
            let events = Arc::new(Mutex::new(Vec::new()));
            let events_clone = Arc::clone(&events);
            let (actions_tx, actions_rx) = mpsc::channel::<ServerAction>();

            let join = thread::spawn(move || {
                let context = eis::Context::new(server_stream).unwrap();
                let mut handshaker = EisHandshaker::new(&context, 1);
                let deadline = Instant::now() + Duration::from_secs(5);
                let resp = loop {
                    if Instant::now() >= deadline {
                        panic!("mock EIS server timed out during handshake");
                    }
                    match context.read() {
                        Ok(0) => {
                            thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        Ok(_) => {}
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        Err(_) => return,
                    }
                    let mut done = None;
                    while let Some(res) = context.pending_request() {
                        if let PendingRequestResult::Request(req) = res
                            && let Some(r) = handshaker.handle_request(req).unwrap()
                        {
                            done = Some(r);
                            break;
                        }
                    }
                    if let Some(r) = done {
                        break r;
                    }
                };

                let mut converter = EisRequestConverter::new(&context, resp, 1);
                let mut seat_caps = DeviceCapability::Pointer
                    | DeviceCapability::PointerAbsolute
                    | DeviceCapability::Button
                    | DeviceCapability::Scroll
                    | DeviceCapability::Keyboard;
                if with_text_iface {
                    seat_caps |= DeviceCapability::Text;
                }
                let mut seat =
                    (delay != StartupDelay::Seat).then(|| converter.handle().add_seat(Some("test-seat"), seat_caps));
                let _ = context.flush();

                let mut deferred_bind = None;
                let mut active_devices: Vec<reis::request::Device> = Vec::new();
                let mut keyboard_device: Option<reis::request::Device> = None;
                let keymap_bytes: Option<&[u8]> = match keymap_mode {
                    MockKeymap::None => None,
                    MockKeymap::Valid => Some(MULTI_GROUP_XKB_KEYMAP.as_bytes()),
                    MockKeymap::InvalidSyntax => Some(b"not a valid xkb keymap {{{"),
                };
                let keymap_file = keymap_bytes.map(|bytes| {
                    let path = std::env::temp_dir().join(format!(
                        "opendyv-eis-keymap-{}-{:?}.xkb",
                        std::process::id(),
                        thread::current().id()
                    ));
                    let mut f = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create(true)
                        .truncate(true)
                        .open(&path)
                        .unwrap();
                    f.write_all(bytes).unwrap();
                    f.write_all(&[0]).unwrap();
                    f.seek(SeekFrom::Start(0)).unwrap();
                    let _ = std::fs::remove_file(&path);
                    (f, (bytes.len() + 1) as u32)
                });

                loop {
                    while let Ok(action) = actions_rx.try_recv() {
                        match action {
                            ServerAction::Barrier(done) => done.send(()).unwrap(),
                            ServerAction::BlockReads(ready, resume) => {
                                ready.send(()).unwrap();
                                resume.recv_timeout(Duration::from_secs(5)).unwrap();
                            }
                            ServerAction::PauseAll => {
                                for dev in &active_devices {
                                    dev.paused();
                                }
                                let _ = context.flush();
                            }
                            ServerAction::PauseKeyboardOnly => {
                                if let Some(ref kbd_dev) = keyboard_device {
                                    kbd_dev.paused();
                                    let _ = context.flush();
                                }
                            }
                            ServerAction::AddAndPauseSecondaryButtonPointer => {
                                let dev = seat.as_ref().unwrap().add_device(
                                    Some("virtual-rel-pointer"),
                                    eis::device::DeviceType::Virtual,
                                    DeviceCapability::Pointer | DeviceCapability::Button,
                                    |_| {},
                                );
                                dev.paused();
                                active_devices.push(dev);
                                let _ = context.flush();
                            }
                            ServerAction::ResumeAll => {
                                for dev in &active_devices {
                                    dev.resumed();
                                }
                                let _ = context.flush();
                            }
                            ServerAction::SetKeyboardModifiers { depressed, latched, locked, group } => {
                                if let Some(ref kbd_dev) = keyboard_device
                                    && let Some(kbd) = kbd_dev.interface::<eis::Keyboard>()
                                {
                                    converter.handle().with_next_serial(|serial| {
                                        kbd.modifiers(serial, depressed, latched, locked, group);
                                    });
                                    let _ = context.flush();
                                }
                            }
                            ServerAction::ReplaceAbsPointer((ox, oy, w, h)) => {
                                let dev = seat.as_ref().unwrap().add_device(
                                    Some("virtual-pointer-hotplug"),
                                    eis::device::DeviceType::Virtual,
                                    DeviceCapability::PointerAbsolute | DeviceCapability::Button,
                                    |d| {
                                        d.device().region(ox, oy, w, h, 1.0);
                                    },
                                );
                                if dev.device().version() < 3 {
                                    dev.resumed();
                                }
                                active_devices.push(dev);
                                let _ = context.flush();
                            }
                            ServerAction::Disconnect(reason) => {
                                converter.handle().disconnected(eis::connection::DisconnectReason::Error, Some(reason));
                                let _ = context.flush();
                            }
                        }
                    }

                    match context.read() {
                        Ok(0) => {
                            thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        Ok(_) => {}
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        Err(_) => break,
                    }

                    while let Some(res) = context.pending_request() {
                        if let PendingRequestResult::Request(req) = res {
                            // Model a compositor that acknowledges sync before its backend
                            // has finished provisioning the devices requested by seat.bind.
                            if delay == StartupDelay::Bind
                                && matches!(req, eis::Request::Seat(_, eis::seat::Request::Bind { .. }))
                            {
                                deferred_bind = Some(req);
                                continue;
                            }
                            let sync =
                                matches!(req, eis::Request::Connection(_, eis::connection::Request::Sync { .. }));
                            let _ = converter.handle_request(req);
                            if sync && seat.is_none() {
                                context.flush().unwrap();
                                thread::sleep(Duration::from_millis(30));
                                seat = Some(converter.handle().add_seat(Some("test-seat"), seat_caps));
                                let _ = context.flush();
                            }
                            if sync && let Some(bind) = deferred_bind.take() {
                                thread::sleep(Duration::from_millis(30));
                                converter.handle_request(bind).unwrap();
                            }
                        }
                        while let Some(req) = converter.next_request() {
                            match req {
                                EisRequest::Bind(bind) => {
                                    let caps: BitFlags<DeviceCapability> = bind.capabilities;
                                    if active_devices.is_empty() {
                                        let ptr_caps = caps
                                            & (DeviceCapability::Pointer
                                                | DeviceCapability::PointerAbsolute
                                                | DeviceCapability::Button
                                                | DeviceCapability::Scroll);
                                        if !ptr_caps.is_empty() {
                                            for (idx, maybe_region) in pointer_regions.iter().enumerate() {
                                                let dev_caps = if idx == 0 {
                                                    ptr_caps
                                                } else {
                                                    DeviceCapability::PointerAbsolute.into()
                                                };
                                                let dev = bind.seat.add_device(
                                                    Some(&format!("virtual-pointer-{idx}")),
                                                    eis::device::DeviceType::Virtual,
                                                    dev_caps,
                                                    |d| {
                                                        if let Some((ox, oy, w, h)) = maybe_region {
                                                            d.device().region(*ox, *oy, *w, *h, 1.0);
                                                        }
                                                    },
                                                );
                                                // For EIS v3 devices, wait for client `device.ready()` before resuming!
                                                if dev.device().version() < 3 {
                                                    dev.resumed();
                                                }
                                                active_devices.push(dev);
                                            }
                                        }

                                        let kbd_caps = caps & (DeviceCapability::Keyboard | DeviceCapability::Text);
                                        if !kbd_caps.is_empty() {
                                            let dev = bind.seat.add_device(
                                                Some("virtual-keyboard"),
                                                eis::device::DeviceType::Virtual,
                                                kbd_caps,
                                                |d| {
                                                    if let Some((ref f, len)) = keymap_file
                                                        && let Some(kbd) = d.interface::<eis::Keyboard>()
                                                    {
                                                        kbd.keymap(eis::keyboard::KeymapType::Xkb, len, f.as_fd());
                                                    }
                                                },
                                            );
                                            if dev.device().version() < 3 {
                                                dev.resumed();
                                            }
                                            keyboard_device = Some(dev.clone());
                                            active_devices.push(dev);
                                        }
                                        let _ = context.flush();
                                    }
                                }
                                EisRequest::Ready(ready) => {
                                    events_clone.lock().unwrap().push(RecordedEisEvent::DeviceReady);
                                    if delay == StartupDelay::NoKeyboardResume
                                        && keyboard_device
                                            .as_ref()
                                            .is_some_and(|kbd| kbd.device() == ready.device.device())
                                    {
                                        continue;
                                    }
                                    ready.device.resumed();
                                    let _ = context.flush();
                                }
                                EisRequest::DeviceStartEmulating(_) => {
                                    events_clone.lock().unwrap().push(RecordedEisEvent::StartEmulating);
                                }
                                EisRequest::DeviceStopEmulating(_) => {
                                    events_clone.lock().unwrap().push(RecordedEisEvent::StopEmulating);
                                }
                                EisRequest::PointerMotionAbsolute(m) => {
                                    events_clone
                                        .lock()
                                        .unwrap()
                                        .push(RecordedEisEvent::MotionAbs(m.dx_absolute, m.dy_absolute));
                                }
                                EisRequest::PointerMotion(m) => {
                                    events_clone.lock().unwrap().push(RecordedEisEvent::MotionRel(m.dx, m.dy));
                                }
                                EisRequest::Button(b) => {
                                    events_clone.lock().unwrap().push(RecordedEisEvent::Button(
                                        b.button,
                                        b.state == eis::button::ButtonState::Press,
                                    ));
                                }
                                EisRequest::ScrollDiscrete(s) => {
                                    events_clone
                                        .lock()
                                        .unwrap()
                                        .push(RecordedEisEvent::ScrollDiscrete(s.discrete_dx, s.discrete_dy));
                                }
                                EisRequest::KeyboardKey(k) => {
                                    events_clone
                                        .lock()
                                        .unwrap()
                                        .push(RecordedEisEvent::Key(k.key, k.state == eis::keyboard::KeyState::Press));
                                }
                                EisRequest::TextUtf8(t) => {
                                    events_clone.lock().unwrap().push(RecordedEisEvent::TextUtf8(t.text));
                                }
                                EisRequest::Disconnect => {
                                    events_clone.lock().unwrap().push(RecordedEisEvent::Disconnect);
                                    return;
                                }
                                _ => {}
                            }
                        }
                    }
                    let _ = context.flush();
                }
            });

            (client_stream, Self { events, actions_tx, join: Some(join) })
        }

        fn block_reads(&self) -> mpsc::Sender<()> {
            let (ready, blocked) = mpsc::channel();
            let (resume, wait) = mpsc::channel();
            self.actions_tx.send(ServerAction::BlockReads(ready, wait)).unwrap();
            blocked.recv_timeout(Duration::from_secs(2)).unwrap();
            resume
        }

        fn finish(mut self) -> Vec<RecordedEisEvent> {
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
            self.events.lock().unwrap().clone()
        }
    }

    fn wayland_display() -> DisplayInfo {
        DisplayInfo {
            id: 1,
            name: "DP-1".into(),
            x: 100,
            y: 50,
            width: 1920,
            height: 1080,
            scale_factor: 2.0,
            is_primary: true,
        }
    }

    fn eis_executor(stream: UnixStream, display: DisplayInfo) -> DesktopCommandExecutor {
        eis_executor_with_cancel(stream, display, None)
    }

    fn eis_executor_with_cancel(
        stream: UnixStream,
        display: DisplayInfo,
        cancel_after_flush: Option<(usize, tokio::sync::watch::Sender<bool>)>,
    ) -> DesktopCommandExecutor {
        let display_for_eis = display.clone();
        let factory: DriverFactory = Box::new(move |_| {
            let mut eis = EisClient::from_stream(stream, display_for_eis, EIS_SETUP_TIMEOUT)?;
            if let Some((mut remaining, sender)) = cancel_after_flush {
                eis.after_flush = Some(Box::new(move || {
                    if remaining > 0 {
                        remaining -= 1;
                        if remaining == 0 {
                            sender.send_replace(true);
                        }
                    }
                }));
            }
            let driver = PortalEisDriver { eis: Some(eis), portal: None, just_torn_down: false };
            Ok((Box::new(driver) as Box<dyn InputDriver>, CoordMode::WaylandLogical))
        });
        DesktopCommandExecutor::new_with_driver_factory(
            ExecutorConfig {
                dry_run: false,
                display,
                ghost: None,
                force_backend: Some(InputBackendKind::LinuxWaylandPortal),
                privacy: None,
            },
            Arc::new(OverlayState::new()),
            factory,
            CoordMode::WaylandLogical,
        )
        .unwrap()
    }

    fn input_events(events: Vec<RecordedEisEvent>) -> Vec<RecordedEisEvent> {
        events
            .into_iter()
            .filter(|e| {
                !matches!(
                    e,
                    RecordedEisEvent::DeviceReady
                        | RecordedEisEvent::StartEmulating
                        | RecordedEisEvent::StopEmulating
                        | RecordedEisEvent::Disconnect
                )
            })
            .collect()
    }

    async fn assert_cancelled_input(command: CommandBody, after: usize, mut expected: Vec<RecordedEisEvent>) {
        let (stream, server) = MockEisServer::spawn(false, false, vec![(100, 50, 1920, 1080)]);
        let (tx, rx) = tokio::sync::watch::channel(false);
        let exec = eis_executor_with_cancel(stream, wayland_display(), Some((after, tx)));
        let result = exec.execute_cancellable("cancel", &command, Some(&rx)).await;
        assert!(!result.ok);
        assert!(result.error.unwrap().contains("cancelled"));
        assert!(exec.execute("next", &parse_dsl_line("press a").unwrap()).await.ok);
        exec.release_all().await.unwrap();
        drop(exec);
        expected.extend([RecordedEisEvent::Key(KEY_A, true), RecordedEisEvent::Key(KEY_A, false)]);
        let events = server.finish();
        assert_eq!(events.last(), Some(&RecordedEisEvent::Disconnect));
        assert_eq!(input_events(events), expected);
    }

    #[tokio::test]
    async fn cancel_drag_after_press_releases_button_without_destination_motion() {
        let mut drag = CommandBody::empty(CommandKind::Drag);
        drag.from = Some(CommandPoint { x: 10.0, y: 20.0 });
        drag.to = Some(CommandPoint { x: 40.0, y: 60.0 });
        assert_cancelled_input(
            drag,
            2,
            vec![
                RecordedEisEvent::MotionAbs(110.0, 70.0),
                RecordedEisEvent::Button(BTN_LEFT, true),
                RecordedEisEvent::Button(BTN_LEFT, false),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn cancel_scroll_inside_chunk_skips_remaining_ticks_and_axis() {
        assert_cancelled_input(
            parse_dsl_line("scroll -1200,240").unwrap(),
            2,
            vec![RecordedEisEvent::ScrollDiscrete(0, -120); 2],
        )
        .await;
    }

    #[tokio::test]
    async fn cancel_fallback_text_after_controls_unwinds_temporary_shift() {
        let mut cmd = CommandBody::empty(CommandKind::Text);
        cmd.text = Some("a\t\nAend".into());
        assert_cancelled_input(
            cmd,
            4,
            vec![
                RecordedEisEvent::Key(KEY_A, true),
                RecordedEisEvent::Key(KEY_A, false),
                RecordedEisEvent::Key(KEY_TAB, true),
                RecordedEisEvent::Key(KEY_TAB, false),
                RecordedEisEvent::Key(KEY_ENTER, true),
                RecordedEisEvent::Key(KEY_ENTER, false),
                RecordedEisEvent::Key(KEY_LEFTSHIFT, true),
                RecordedEisEvent::Key(KEY_LEFTSHIFT, false),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn cancel_shifted_hotkey_releases_synthetic_shift_then_held_control() {
        assert_cancelled_input(
            parse_dsl_line("hotkey ctrl+plus").unwrap(),
            2,
            vec![
                RecordedEisEvent::Key(KEY_LEFTCTRL, true),
                RecordedEisEvent::Key(KEY_LEFTSHIFT, true),
                RecordedEisEvent::Key(KEY_LEFTSHIFT, false),
                RecordedEisEvent::Key(KEY_LEFTCTRL, false),
            ],
        )
        .await;
    }

    fn change_after_first_flush(action: ServerAction) -> (EisClient, MockEisServer) {
        let (stream, server) = MockEisServer::spawn(false, true, vec![(100, 50, 1920, 1080)]);
        let mut eis = EisClient::from_stream(stream, wayland_display(), EIS_SETUP_TIMEOUT).unwrap();
        let actions = server.actions_tx.clone();
        let mut pending = Some(action);
        eis.after_flush = Some(Box::new(move || {
            if let Some(action) = pending.take() {
                let (tx, rx) = mpsc::channel();
                actions.send(action).unwrap();
                actions.send(ServerAction::Barrier(tx)).unwrap();
                rx.recv_timeout(Duration::from_secs(2)).unwrap();
            }
        }));
        (eis, server)
    }

    #[test]
    fn scroll_stops_when_device_pauses_between_ticks() {
        let (mut eis, server) = change_after_first_flush(ServerAction::PauseAll);
        assert!(eis.scroll(3, Axis::Vertical).is_err());
        drop(eis);
        assert_eq!(input_events(server.finish()), [RecordedEisEvent::ScrollDiscrete(0, 120)]);
    }

    #[test]
    fn fallback_text_uses_current_group_between_characters() {
        let (mut eis, server) = change_after_first_flush(ServerAction::SetKeyboardModifiers {
            depressed: 0,
            latched: 0,
            locked: 0,
            group: 1,
        });
        eis.text("yy").unwrap();
        drop(eis);
        assert_eq!(
            input_events(server.finish()),
            [
                RecordedEisEvent::Key(33, true),
                RecordedEisEvent::Key(33, false),
                RecordedEisEvent::Key(32, true),
                RecordedEisEvent::Key(32, false),
            ]
        );
    }

    #[test]
    fn releasing_injected_shift_preserves_independently_held_shift() {
        let (stream, server) = MockEisServer::spawn(false, true, vec![(100, 50, 1920, 1080)]);
        let mut eis = EisClient::from_stream(stream, wayland_display(), EIS_SETUP_TIMEOUT).unwrap();
        server
            .actions_tx
            .send(ServerAction::SetKeyboardModifiers { depressed: 1, latched: 0, locked: 0, group: 0 })
            .unwrap();
        let resume = server.block_reads();
        eis.key(Key::Shift, Direction::Press).unwrap();
        eis.key(Key::Shift, Direction::Release).unwrap();
        let pending = eis.text("a");
        resume.send(()).unwrap();
        eis.sync_roundtrip(Instant::now() + EIS_SETUP_TIMEOUT).unwrap();
        let synced = eis.text("a");
        eis.text("A").unwrap();
        drop(eis);
        let events = input_events(server.finish());
        assert!(pending.is_err() && synced.is_err(), "pending={pending:?}, synced={synced:?}, events={events:?}");
        assert_eq!(
            events,
            [
                RecordedEisEvent::Key(KEY_LEFTSHIFT, true),
                RecordedEisEvent::Key(KEY_LEFTSHIFT, false),
                RecordedEisEvent::Key(KEY_A, true),
                RecordedEisEvent::Key(KEY_A, false),
            ]
        );
    }

    #[test]
    fn delayed_shift_echoes_do_not_lowercase_the_next_character() {
        let (stream, server) = MockEisServer::spawn(false, true, vec![(100, 50, 1920, 1080)]);
        let mut eis = EisClient::from_stream(stream, wayland_display(), EIS_SETUP_TIMEOUT).unwrap();
        let resume = server.block_reads();
        let actions = server.actions_tx.clone();
        let (finish_echoes, wait) = mpsc::channel();
        let mut wait = Some(wait);
        let mut count = 0;
        eis.after_flush = Some(Box::new(move || {
            count += 1;
            if count == 4 {
                for depressed in [1, 0, 1] {
                    actions
                        .send(ServerAction::SetKeyboardModifiers { depressed, latched: 0, locked: 0, group: 0 })
                        .unwrap();
                }
                let (ready, blocked) = mpsc::channel();
                actions.send(ServerAction::BlockReads(ready, wait.take().unwrap())).unwrap();
                resume.send(()).unwrap();
                blocked.recv_timeout(Duration::from_secs(2)).unwrap();
            }
        }));
        eis.text("AAA").unwrap();
        eis.after_flush = None;
        server
            .actions_tx
            .send(ServerAction::SetKeyboardModifiers { depressed: 0, latched: 0, locked: 0, group: 0 })
            .unwrap();
        finish_echoes.send(()).unwrap();
        eis.sync_roundtrip(Instant::now() + EIS_SETUP_TIMEOUT).unwrap();
        server
            .actions_tx
            .send(ServerAction::SetKeyboardModifiers { depressed: 1, latched: 0, locked: 0, group: 0 })
            .unwrap();
        let (tx, rx) = mpsc::channel();
        server.actions_tx.send(ServerAction::Barrier(tx)).unwrap();
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        eis.text("A").unwrap();
        drop(eis);
        let mut expected = Vec::new();
        for _ in 0..3 {
            expected.extend([
                RecordedEisEvent::Key(KEY_LEFTSHIFT, true),
                RecordedEisEvent::Key(KEY_A, true),
                RecordedEisEvent::Key(KEY_A, false),
                RecordedEisEvent::Key(KEY_LEFTSHIFT, false),
            ]);
        }
        expected.extend([RecordedEisEvent::Key(KEY_A, true), RecordedEisEvent::Key(KEY_A, false)]);
        assert_eq!(input_events(server.finish()), expected);
    }

    #[test]
    fn temporary_shift_echo_preserves_shifted_key() {
        let (mut eis, server) = change_after_first_flush(ServerAction::SetKeyboardModifiers {
            depressed: 1,
            latched: 0,
            locked: 0,
            group: 0,
        });
        eis.text("Y").unwrap();
        drop(eis);
        assert_eq!(
            input_events(server.finish()),
            [
                RecordedEisEvent::Key(KEY_LEFTSHIFT, true),
                RecordedEisEvent::Key(33, true),
                RecordedEisEvent::Key(33, false),
                RecordedEisEvent::Key(KEY_LEFTSHIFT, false),
            ]
        );
    }

    #[test]
    fn layout_change_during_temporary_shift_aborts_and_releases_shift() {
        let (mut eis, server) = change_after_first_flush(ServerAction::SetKeyboardModifiers {
            depressed: 1,
            latched: 0,
            locked: 0,
            group: 1,
        });
        assert!(eis.text("Y").is_err());
        eis.text("y").unwrap();
        drop(eis);
        assert_eq!(
            input_events(server.finish()),
            [
                RecordedEisEvent::Key(KEY_LEFTSHIFT, true),
                RecordedEisEvent::Key(KEY_LEFTSHIFT, false),
                RecordedEisEvent::Key(32, true),
                RecordedEisEvent::Key(32, false),
            ]
        );
    }

    #[test]
    fn cancellation_interrupts_keyboard_validation_before_unreachable_character() {
        let (stream, server) = MockEisServer::spawn(false, true, vec![(100, 50, 1920, 1080)]);
        let eis = EisClient::from_stream(stream, wayland_display(), EIS_SETUP_TIMEOUT).unwrap();
        let driver = PortalEisDriver { eis: Some(eis), portal: None, just_torn_down: false };
        let checks = std::cell::Cell::new(0);
        let err = driver
            .validate_text_cancellable("aaaa@", &|| {
                checks.set(checks.get() + 1);
                checks.get() >= 3
            })
            .unwrap_err();
        assert!(err.to_string().contains("cancelled"));
        assert!(driver.validate_text("aaaa@").unwrap_err().to_string().contains("not reachable"));
        drop(driver);
        assert!(input_events(server.finish()).is_empty());
    }

    #[test]
    fn failed_socket_invalidates_all_holds_once() {
        let (stream, server) = MockEisServer::spawn(false, false, vec![(100, 50, 1920, 1080)]);
        let socket = stream.try_clone().unwrap();
        let eis = EisClient::from_stream(stream, wayland_display(), EIS_SETUP_TIMEOUT).unwrap();
        let mut driver = PortalEisDriver { eis: Some(eis), portal: None, just_torn_down: false };
        driver.key(Key::Control, Direction::Press).unwrap();
        socket.shutdown(std::net::Shutdown::Both).unwrap();
        assert!(driver.scroll_cancellable(1, Axis::Vertical, &|| false).is_err());
        assert!(driver.take_invalidated_holds().all);
        assert!(!driver.take_invalidated_holds().all);
        assert!(driver.text("a").unwrap_err().to_string().contains("earlier I/O failure"));
        server.finish();
    }

    #[test]
    fn timeout_before_queuing_input_keeps_the_session_usable() {
        let (stream, server) = MockEisServer::spawn(false, false, vec![(100, 50, 1920, 1080)]);
        let mut eis = EisClient::from_stream(stream, wayland_display(), EIS_SETUP_TIMEOUT).unwrap();
        let (device, _, _) = eis.active_device_with::<ei::Scroll>().unwrap();
        let resume = server.block_reads();
        while poll_fd_events(eis.context.as_raw_fd(), libc::POLLOUT, Instant::now() + Duration::from_millis(5)).is_ok()
        {
            device.frame(eis.last_serial, monotonic_micros());
            eis.flush().unwrap();
        }
        let mut driver = PortalEisDriver { eis: Some(eis), portal: None, just_torn_down: false };
        let err = driver.scroll(1, Axis::Vertical).unwrap_err();
        assert!(err.to_string().contains("timed out"));
        resume.send(()).unwrap();
        driver.scroll(1, Axis::Horizontal).unwrap();
        driver.eis_mut().unwrap().sync_roundtrip(Instant::now() + EIS_SETUP_TIMEOUT).unwrap();
        drop(driver);
        assert_eq!(input_events(server.finish()), [RecordedEisEvent::ScrollDiscrete(120, 0)]);
    }

    #[test]
    fn cancel_while_socket_is_full_keeps_session_without_replaying_input() {
        let (stream, server) = MockEisServer::spawn(false, false, vec![(100, 50, 1920, 1080)]);
        let mut eis = EisClient::from_stream(stream, wayland_display(), EIS_SETUP_TIMEOUT).unwrap();
        let (device, _, _) = eis.active_device_with::<ei::Scroll>().unwrap();
        let resume = server.block_reads();
        loop {
            device.frame(eis.last_serial, monotonic_micros());
            if !eis.try_flush().unwrap() {
                break;
            }
        }
        let mut driver = PortalEisDriver { eis: Some(eis), portal: None, just_torn_down: false };
        let start = Instant::now();
        let err =
            driver.scroll_cancellable(3, Axis::Vertical, &|| start.elapsed() >= Duration::from_millis(20)).unwrap_err();
        assert!(err.to_string().contains("cancelled"));
        assert!(start.elapsed() < EIS_FLUSH_TIMEOUT / 2);
        resume.send(()).unwrap();
        driver.scroll(1, Axis::Horizontal).unwrap();
        driver.eis_mut().unwrap().sync_roundtrip(Instant::now() + EIS_SETUP_TIMEOUT).unwrap();
        drop(driver);
        assert_eq!(input_events(server.finish()), [RecordedEisEvent::ScrollDiscrete(120, 0)]);
    }

    #[test]
    fn resolve_libei_socket_handles_absolute_relative_and_stale_sockets() {
        assert_eq!(
            resolve_libei_socket_path(Some(OsStr::new("/run/eis.sock")), None),
            Some(PathBuf::from("/run/eis.sock"))
        );
        assert_eq!(
            resolve_libei_socket_path(Some(OsStr::new("eis-0")), Some(OsStr::new("/run/user/1000"))),
            Some(PathBuf::from("/run/user/1000/eis-0"))
        );
        assert_eq!(resolve_libei_socket_path(Some(OsStr::new("eis-0")), None), None);
        assert_eq!(resolve_libei_socket_path(Some(OsStr::new("")), Some(OsStr::new("/run/user/1000"))), None);

        // Live Unix stream socket connects; stale socket file fails instead of masking portal.
        let dir = std::env::temp_dir().join(format!(
            "opendyv-eis-sock-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("eis-0");
        let listener = UnixListener::bind(&sock).unwrap();
        assert!(connect_unix_stream_with_timeout(&sock, Duration::from_millis(200)).is_ok());
        drop(listener);
        assert!(sock.exists());
        assert!(connect_unix_stream_with_timeout(&sock, Duration::from_millis(200)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn portal_eis_executes_full_command_set_with_xkb_keymap_v3_ready_and_releases_on_drop() {
        let (stream, server) = MockEisServer::spawn(false, true, vec![(100, 50, 1920, 1080)]);
        let exec = eis_executor(stream, wayland_display());

        // Move abs (logical coords: 100+200=300, 50+300=350 - NOT multiplied by scale_factor!)
        let res = exec.execute("1", &parse_dsl_line("move 200,300").unwrap()).await;
        assert!(res.ok, "move failed: {:?}", res.error);
        // Move rel
        let mut rel = CommandBody::empty(CommandKind::Move);
        rel.x = Some(-25.0);
        rel.y = Some(15.0);
        rel.relative = Some(true);
        assert!(exec.execute("2", &rel).await.ok);
        // Double click left, single right
        let mut dbl = CommandBody::empty(CommandKind::Click);
        dbl.action = Some("double".into());
        assert!(exec.execute("3", &dbl).await.ok);
        assert!(exec.execute("4", &parse_dsl_line("click right").unwrap()).await.ok);
        // Drag from (10,20) to (40,60)
        let mut drag = CommandBody::empty(CommandKind::Drag);
        drag.button = Some("middle".into());
        drag.from = Some(CommandPoint { x: 10.0, y: 20.0 });
        drag.to = Some(CommandPoint { x: 40.0, y: 60.0 });
        assert!(exec.execute("5", &drag).await.ok);
        // Scroll dy=-120 (up 1 -> -120), dx=240 (right 2 -> +240)
        assert!(exec.execute("6", &parse_dsl_line("scroll -120,240").unwrap()).await.ok);
        // Text via XKB keymap ("aA+z" exercises level 0, level 1 with Shift, and group 0 `z` -> evdev 32)
        assert!(exec.execute("7", &parse_dsl_line("type aA+z").unwrap()).await.ok);
        // Press delete
        assert!(exec.execute("8", &parse_dsl_line("press delete").unwrap()).await.ok);
        // Hotkey ctrl+shift+plus (reuses Shift cleanly)
        assert!(exec.execute("9", &parse_dsl_line("hotkey ctrl+shift+plus").unwrap()).await.ok);
        // Hold left button and shift, then drop without calling release -> LIFO teardown!
        assert!(exec.execute("10", &parse_dsl_line("hold left").unwrap()).await.ok);
        assert!(exec.execute("11", &parse_dsl_line("hold shift").unwrap()).await.ok);

        std::thread::spawn(move || drop(exec)).join().unwrap();
        let events = server.finish();

        assert!(events.contains(&RecordedEisEvent::DeviceReady), "EIS v3 client must send device.ready()");
        assert!(events.contains(&RecordedEisEvent::StartEmulating));
        assert!(events.contains(&RecordedEisEvent::StopEmulating));
        assert_eq!(events.last(), Some(&RecordedEisEvent::Disconnect));

        let input_events = input_events(events);

        assert_eq!(
            input_events,
            vec![
                RecordedEisEvent::MotionAbs(300.0, 350.0),
                RecordedEisEvent::MotionRel(-25.0, 15.0),
                RecordedEisEvent::Button(BTN_LEFT, true),
                RecordedEisEvent::Button(BTN_LEFT, false),
                RecordedEisEvent::Button(BTN_LEFT, true),
                RecordedEisEvent::Button(BTN_LEFT, false),
                RecordedEisEvent::Button(BTN_RIGHT, true),
                RecordedEisEvent::Button(BTN_RIGHT, false),
                RecordedEisEvent::MotionAbs(110.0, 70.0),
                RecordedEisEvent::Button(BTN_MIDDLE, true),
                RecordedEisEvent::MotionAbs(140.0, 110.0),
                RecordedEisEvent::Button(BTN_MIDDLE, false),
                RecordedEisEvent::ScrollDiscrete(0, -120),
                RecordedEisEvent::ScrollDiscrete(120, 0),
                RecordedEisEvent::ScrollDiscrete(120, 0),
                // "aA+z" -> a (30), Shift+a (30), Shift+= (13), z (32)
                RecordedEisEvent::Key(KEY_A, true),
                RecordedEisEvent::Key(KEY_A, false),
                RecordedEisEvent::Key(KEY_LEFTSHIFT, true),
                RecordedEisEvent::Key(KEY_A, true),
                RecordedEisEvent::Key(KEY_A, false),
                RecordedEisEvent::Key(KEY_LEFTSHIFT, false),
                RecordedEisEvent::Key(KEY_LEFTSHIFT, true),
                RecordedEisEvent::Key(KEY_EQUAL, true),
                RecordedEisEvent::Key(KEY_EQUAL, false),
                RecordedEisEvent::Key(KEY_LEFTSHIFT, false),
                RecordedEisEvent::Key(32, true),
                RecordedEisEvent::Key(32, false),
                // press delete
                RecordedEisEvent::Key(KEY_DELETE, true),
                RecordedEisEvent::Key(KEY_DELETE, false),
                // hotkey ctrl+shift+plus
                RecordedEisEvent::Key(KEY_LEFTCTRL, true),
                RecordedEisEvent::Key(KEY_LEFTSHIFT, true),
                RecordedEisEvent::Key(KEY_EQUAL, true),
                RecordedEisEvent::Key(KEY_EQUAL, false),
                RecordedEisEvent::Key(KEY_LEFTSHIFT, false),
                RecordedEisEvent::Key(KEY_LEFTCTRL, false),
                // hold left + hold shift -> Drop LIFO release (shift then left)
                RecordedEisEvent::Button(BTN_LEFT, true),
                RecordedEisEvent::Key(KEY_LEFTSHIFT, true),
                RecordedEisEvent::Key(KEY_LEFTSHIFT, false),
                RecordedEisEvent::Button(BTN_LEFT, false),
            ]
        );
    }

    #[tokio::test]
    async fn portal_eis_tracks_active_xkb_group_and_rejects_unreachable_altgr_symbols() {
        let (stream, server) = MockEisServer::spawn(false, true, vec![(100, 50, 1920, 1080)]);
        let exec = eis_executor(stream, wayland_display());

        // Group 0 ("US"): `y` is on evdev 33.
        assert!(exec.execute("g0", &parse_dsl_line("press y").unwrap()).await.ok);

        // Switch active group to 1 ("DE"): `y` moves to evdev 32!
        server
            .actions_tx
            .send(ServerAction::SetKeyboardModifiers { depressed: 0, latched: 0, locked: 0, group: 1 })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(exec.execute("g1", &parse_dsl_line("press y").unwrap()).await.ok);

        // `@` lives only on Level 3 (AltGr/Mod5) in this keymap; must return an error instead of
        // silently falling back to US Shift+2!
        let bad_key = exec.execute("at", &parse_dsl_line("press @").unwrap()).await;
        assert!(!bad_key.ok);
        assert!(bad_key.error.as_deref().unwrap().contains("not reachable in active XKB layout group 1"));

        let bad_text = exec.execute("att", &parse_dsl_line("type a@b").unwrap()).await;
        assert!(!bad_text.ok);
        assert!(bad_text.error.as_deref().unwrap().contains("not reachable in active XKB layout group 1"));

        std::thread::spawn(move || drop(exec)).join().unwrap();
        let keys: Vec<(u32, bool)> = server
            .finish()
            .into_iter()
            .filter_map(|e| match e {
                RecordedEisEvent::Key(c, p) => Some((c, p)),
                _ => None,
            })
            .collect();
        // Zero keys emitted for the rejected `press @` and `type a@b`!
        assert_eq!(keys, vec![(33, true), (33, false), (32, true), (32, false)]);
    }

    #[tokio::test]
    async fn portal_eis_honors_capslock_modifiers_releases_original_evdev_after_group_switch_and_rejects_bad_keymap() {
        // 1. CapsLock (Lock bit = 1 << 1 = 0x2) flips `a`/`A` resolution without double-shifting,
        // and holding `y` in group 0 (evdev 33) then switching to group 1 releases evdev 33 (NOT 32).
        {
            let (stream, server) = MockEisServer::spawn(false, true, vec![(100, 50, 1920, 1080)]);
            let exec = eis_executor(stream, wayland_display());

            // Hold `y` in group 0 (evdev 33), switch to group 1 (where `y` is evdev 32), repeat
            // `hold y` (must be idempotent and keep evdev 33), then release -> MUST emit 33!
            assert!(exec.execute("h", &parse_dsl_line("hold y").unwrap()).await.ok);
            server
                .actions_tx
                .send(ServerAction::SetKeyboardModifiers { depressed: 0, latched: 0, locked: 0, group: 1 })
                .unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
            assert!(exec.execute("h2", &parse_dsl_line("hold y").unwrap()).await.ok);
            assert!(exec.execute("r", &parse_dsl_line("release").unwrap()).await.ok);

            // Turn on CapsLock (`Lock` = bit 1 = 0x2): `A` needs no Shift, `a` needs Shift.
            server
                .actions_tx
                .send(ServerAction::SetKeyboardModifiers { depressed: 0, latched: 0, locked: 0x2, group: 0 })
                .unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
            assert!(exec.execute("caps", &parse_dsl_line("type Aa").unwrap()).await.ok);

            // Clear CapsLock, hold Shift, simulate compositor echoing `depressed = Shift (0x1)`:
            // - `hotkey shift+a` MUST succeed deterministically
            // - `type a` MUST fail (cannot type literal lowercase while Shift is held)
            // - `type A` MUST succeed without pressing Shift twice
            assert!(exec.execute("hs", &parse_dsl_line("hold shift").unwrap()).await.ok);
            server
                .actions_tx
                .send(ServerAction::SetKeyboardModifiers { depressed: 0x1, latched: 0, locked: 0, group: 0 })
                .unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
            let hk = exec.execute("hksa", &parse_dsl_line("hotkey shift+a").unwrap()).await;
            assert!(hk.ok, "hotkey shift+a with echoed Shift failed: {:?}", hk.error);
            let bad_lower = exec.execute("tl", &parse_dsl_line("type a").unwrap()).await;
            assert!(!bad_lower.ok, "type a while Shift is held must fail");
            let ok_upper = exec.execute("tu", &parse_dsl_line("type A").unwrap()).await;
            assert!(ok_upper.ok, "type A while Shift is held failed: {:?}", ok_upper.error);
            assert!(exec.execute("rs", &parse_dsl_line("release").unwrap()).await.ok);
            // Even BEFORE the compositor echoes `depressed = 0`, an immediate `type A` MUST wrap
            // with Shift rather than trusting the stale cached `depressed = 0x1`!
            let post_rel_upper = exec.execute("tu2", &parse_dsl_line("type A").unwrap()).await;
            assert!(post_rel_upper.ok, "type A right after Shift release failed: {:?}", post_rel_upper.error);

            std::thread::spawn(move || drop(exec)).join().unwrap();
            let keys: Vec<(u32, bool)> = server
                .finish()
                .into_iter()
                .filter_map(|e| match e {
                    RecordedEisEvent::Key(c, p) => Some((c, p)),
                    _ => None,
                })
                .collect();
            assert_eq!(
                keys,
                vec![
                    // hold y (33) -> group switch -> repeated hold y (no-op) -> release emits 33!
                    (33, true),
                    (33, false),
                    // With CapsLock locked: 'A' -> plain KEY_A, 'a' -> Shift + KEY_A
                    (KEY_A, true),
                    (KEY_A, false),
                    (KEY_LEFTSHIFT, true),
                    (KEY_A, true),
                    (KEY_A, false),
                    (KEY_LEFTSHIFT, false),
                    // hold shift -> hotkey shift+a -> rejected type a -> type A -> release shift
                    (KEY_LEFTSHIFT, true),
                    (KEY_A, true),
                    (KEY_A, false),
                    (KEY_A, true),
                    (KEY_A, false),
                    (KEY_LEFTSHIFT, false),
                    // immediate `type A` before compositor echoes Shift=0 MUST wrap with Shift!
                    (KEY_LEFTSHIFT, true),
                    (KEY_A, true),
                    (KEY_A, false),
                    (KEY_LEFTSHIFT, false),
                ]
            );
        }

        // 2. An advertised XKB keymap that fails to compile MUST reject symbolic key injection
        // rather than silently falling back to a hardcoded US keycode table.
        {
            let (stream, server) =
                MockEisServer::spawn_custom(false, MockKeymap::InvalidSyntax, vec![Some((100, 50, 1920, 1080))]);
            let exec = eis_executor(stream, wayland_display());
            let res = exec.execute("k1", &parse_dsl_line("press a").unwrap()).await;
            assert!(!res.ok);
            assert!(res.error.as_deref().unwrap().contains("keymap is unusable"));
            std::thread::spawn(move || drop(exec)).join().unwrap();
            let keys: Vec<(u32, bool)> = server
                .finish()
                .into_iter()
                .filter_map(|e| match e {
                    RecordedEisEvent::Key(c, p) => Some((c, p)),
                    _ => None,
                })
                .collect();
            assert!(keys.is_empty(), "invalid keymap must emit zero keys: {keys:?}");
        }
    }

    #[tokio::test]
    async fn portal_eis_pausing_keyboard_only_preserves_held_mouse_button() {
        let (stream, server) = MockEisServer::spawn(false, true, vec![(100, 50, 1920, 1080)]);
        let exec = eis_executor(stream, wayland_display());

        assert!(exec.execute("hb", &parse_dsl_line("hold left").unwrap()).await.ok);
        assert!(exec.execute("hk", &parse_dsl_line("hold shift").unwrap()).await.ok);

        // Pause BOTH the keyboard device AND a second button-capable pointer device (like KWin's
        // separate relative pointer). The held BTN_LEFT on virtual-pointer-0 MUST stay tracked!
        server.actions_tx.send(ServerAction::PauseKeyboardOnly).unwrap();
        server.actions_tx.send(ServerAction::AddAndPauseSecondaryButtonPointer).unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Touch the worker so it observes the keyboard pause.
        let paused_res = exec.execute("p", &parse_dsl_line("press a").unwrap()).await;
        assert!(!paused_res.ok);

        // Dropping the executor must STILL release BTN_LEFT (not wiped by keyboard pause) and
        // must NOT try to release the invalidated Shift key.
        std::thread::spawn(move || drop(exec)).join().unwrap();
        let events = server.finish();
        let buttons: Vec<(u32, bool)> = events
            .iter()
            .filter_map(|e| match e {
                RecordedEisEvent::Button(c, p) => Some((*c, *p)),
                _ => None,
            })
            .collect();
        let keys: Vec<(u32, bool)> = events
            .iter()
            .filter_map(|e| match e {
                RecordedEisEvent::Key(c, p) => Some((*c, *p)),
                _ => None,
            })
            .collect();
        assert_eq!(buttons, vec![(BTN_LEFT, true), (BTN_LEFT, false)]);
        assert_eq!(keys, vec![(KEY_LEFTSHIFT, true)]);
    }

    #[test]
    fn portal_error_classifier_handles_wrapped_zbus_errors_and_preserves_denials() {
        let unknown_method = ashpd::zbus::Error::FDO(Box::new(ashpd::zbus::fdo::Error::UnknownMethod("no eis".into())));
        assert!(is_portal_eis_unsupported_error(&ashpd::Error::Portal(ashpd::PortalError::ZBus(unknown_method))));
        assert!(is_portal_eis_unsupported_error(&ashpd::Error::RequiresVersion(2, 1)));
        assert!(!is_portal_eis_unsupported_error(&ashpd::Error::Portal(ashpd::PortalError::NotAllowed(
            "denied".into()
        ))));
        assert!(!is_portal_eis_unsupported_error(&ashpd::Error::Portal(ashpd::PortalError::Cancelled(
            "cancelled".into()
        ))));
    }

    #[tokio::test]
    async fn portal_eis_invalidates_holds_on_pause_resume_and_re_presses_hotkey_modifiers() {
        let (stream, server) = MockEisServer::spawn(false, true, vec![(100, 50, 1920, 1080)]);
        let exec = eis_executor(stream, wayland_display());

        assert!(exec.execute("h1", &parse_dsl_line("hold shift").unwrap()).await.ok);

        // Compositor pauses then resumes devices (resetting neutral state).
        server.actions_tx.send(ServerAction::PauseAll).unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        // An execute while paused observes the pause and invalidates holds.
        let paused_res = exec.execute("p1", &parse_dsl_line("press a").unwrap()).await;
        assert!(!paused_res.ok);

        server.actions_tx.send(ServerAction::ResumeAll).unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Now `hotkey shift+a` MUST re-press Shift rather than assuming the pre-pause hold survived.
        let hk_res = exec.execute("hk", &parse_dsl_line("hotkey shift+a").unwrap()).await;
        assert!(hk_res.ok, "hotkey after resume failed: {:?}", hk_res.error);

        std::thread::spawn(move || drop(exec)).join().unwrap();
        let keys: Vec<(u32, bool)> = server
            .finish()
            .into_iter()
            .filter_map(|e| match e {
                RecordedEisEvent::Key(c, p) => Some((c, p)),
                _ => None,
            })
            .collect();
        assert_eq!(
            keys,
            vec![(KEY_LEFTSHIFT, true), (KEY_LEFTSHIFT, true), (KEY_A, true), (KEY_A, false), (KEY_LEFTSHIFT, false),]
        );
    }

    #[tokio::test]
    async fn portal_eis_uses_ei_text_utf8_when_advertised() {
        let (stream, server) = MockEisServer::spawn(true, false, vec![(0, 0, 1920, 1080)]);
        let mut display = wayland_display();
        display.x = 0;
        display.y = 0;
        let exec = eis_executor(stream, display);

        let res = exec.execute("t1", &parse_dsl_line("type hello!").unwrap()).await;
        assert!(res.ok, "unexpected error: {:?}", res.error);
        std::thread::spawn(move || drop(exec)).join().unwrap();
        let events = server.finish();
        assert!(events.contains(&RecordedEisEvent::TextUtf8("hello!".into())));
    }

    #[test]
    fn eis_setup_accepts_a_primary_switch_with_the_original_output_unchanged() {
        let expected = DisplayInfo { x: 0, y: 0, ..wayland_display() };
        let bound = DisplayInfo { is_primary: false, ..expected.clone() };
        let other = DisplayInfo { id: 2, name: "DP-2".into(), x: 1920, ..expected.clone() };
        let layout =
            crate::DisplayDiscovery::with_authority(vec![other, bound], crate::DisplayCoordinateSpace::Logical, true);
        let (stream, server) = MockEisServer::spawn(false, false, vec![(0, 0, 1920, 1080)]);
        let driver = PortalEisDriver::from_stream(stream, expected, None, || Ok(layout)).unwrap();
        drop(driver);
        assert!(input_events(server.finish()).is_empty());
    }

    #[test]
    fn eis_setup_rejects_a_replacement_output_with_the_same_region() {
        let mut live = crate::display::gnome_fractional_discovery();
        let expected = live.primary_for_input_backend(InputBackendKind::LinuxWaylandPortal).unwrap();
        let (stream, server) = MockEisServer::spawn(false, false, vec![(0, 0, 3072, 1728)]);
        let result = PortalEisDriver::from_stream(stream, expected, None, || {
            live.displays[0].name = "DP-1".into();
            Ok(live)
        });
        assert!(matches!(result, Err(PlatformError::Input(ref msg)) if msg.contains("display layout changed")));
        let events = server.finish();
        assert!(events.contains(&RecordedEisEvent::StartEmulating));
        assert_eq!(events.last(), Some(&RecordedEisEvent::Disconnect));
        assert!(input_events(events).is_empty());
    }

    #[tokio::test]
    async fn fractional_eis_sends_logical_center_and_edges_only_to_a_unique_exact_region() {
        let display = crate::display::gnome_fractional_discovery()
            .primary_for_input_backend(InputBackendKind::LinuxWaylandPortal)
            .unwrap();
        let logical = (0, 0, 3072, 1728);
        let (stream, server) = MockEisServer::spawn(false, false, vec![logical]);
        let exec = eis_executor(stream, display.clone());
        for command in ["move 0.5,0.5", "move 0,0", "move 1,1"] {
            let result = exec.execute(command, &parse_dsl_line(command).unwrap()).await;
            assert!(result.ok, "{:?}", result.error);
        }
        std::thread::spawn(move || drop(exec)).join().unwrap();
        assert_eq!(
            input_events(server.finish()),
            vec![
                RecordedEisEvent::MotionAbs(1536.0, 864.0),
                RecordedEisEvent::MotionAbs(0.0, 0.0),
                RecordedEisEvent::MotionAbs(3071.0, 1727.0),
            ]
        );

        for regions in
            [vec![(0, 0, 3840, 2160)], vec![(0, 0, 6144, 3456)], vec![(3072, 0, 3072, 1728)], vec![logical, logical]]
        {
            let (stream, server) = MockEisServer::spawn(false, false, regions);
            let exec = eis_executor(stream, display.clone());
            assert!(!exec.execute("click", &parse_dsl_line("click left").unwrap()).await.ok);
            assert!(!exec.execute("move", &parse_dsl_line("move 0.5,0.5").unwrap()).await.ok);
            std::thread::spawn(move || drop(exec)).join().unwrap();
            assert!(input_events(server.finish()).is_empty());
        }
    }

    #[tokio::test]
    async fn portal_eis_waits_for_delayed_keyboard_before_alt_tab() {
        assert_delayed_alt_tab(StartupDelay::Bind).await;
    }

    #[tokio::test]
    async fn portal_eis_waits_for_seat_after_first_sync() {
        assert_delayed_alt_tab(StartupDelay::Seat).await;
    }

    fn pointer_with_pending_keyboard() -> (EisClient, MockEisServer) {
        let (stream, server) = MockEisServer::spawn_with_delay(
            false,
            MockKeymap::None,
            vec![Some((0, 0, 1920, 1080))],
            StartupDelay::NoKeyboardResume,
        );
        let client = EisClient::from_stream(stream, wayland_display(), Duration::from_secs(2)).unwrap();
        assert!(client.active_device_with::<ei::Pointer>().is_some());
        assert!(client.active_device_with::<ei::Keyboard>().is_none());
        (client, server)
    }

    #[test]
    fn portal_eis_waits_for_first_keyboard_resume_with_active_pointer() {
        let (mut client, server) = pointer_with_pending_keyboard();
        let actions = server.actions_tx.clone();
        let resume = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            actions.send(ServerAction::ResumeAll).unwrap();
        });
        let result = client.key(Key::Tab, Direction::Click);
        resume.join().unwrap();
        result.unwrap();
        drop(client);
        assert_eq!(
            input_events(server.finish()),
            vec![RecordedEisEvent::Key(KEY_TAB, true), RecordedEisEvent::Key(KEY_TAB, false),]
        );
    }

    #[test]
    fn portal_eis_unavailable_keyboard_does_not_block_pointer_or_emit_keys() {
        let (mut client, server) = pointer_with_pending_keyboard();
        let stop = Instant::now() + Duration::from_millis(30);
        let err = client.key_cancellable(Key::Tab, Direction::Click, &|| Instant::now() >= stop).unwrap_err();
        assert!(err.to_string().contains("cancelled"), "{err}");
        drop(client);
        assert!(input_events(server.finish()).is_empty());
    }

    async fn assert_delayed_alt_tab(delay: StartupDelay) {
        let regions = vec![];
        let (stream, server) = MockEisServer::spawn_with_delay(false, MockKeymap::None, regions, delay);
        let exec = eis_executor(stream, wayland_display());
        let result = exec.execute("switch", &parse_dsl_line("hotkey alt+tab").unwrap()).await;
        assert!(result.ok, "{:?}", result.error);
        exec.release_all().await.unwrap();
        drop(exec);
        assert_eq!(
            input_events(server.finish()),
            vec![
                RecordedEisEvent::Key(KEY_LEFTALT, true),
                RecordedEisEvent::Key(KEY_TAB, true),
                RecordedEisEvent::Key(KEY_TAB, false),
                RecordedEisEvent::Key(KEY_LEFTALT, false),
            ]
        );
    }

    #[tokio::test]
    async fn portal_eis_pins_matching_device_rejects_ambiguity_hotplug_out_of_region_and_disconnect() {
        // 1. Partially overlapping single-device region AND zero-region device are both rejected
        // instead of blindly accepting unverified coordinates.
        {
            let (stream, server) = MockEisServer::spawn(false, false, vec![(0, 0, 500, 500)]);
            let exec = eis_executor(stream, wayland_display());
            let res = exec.execute("m1", &parse_dsl_line("move 20,20").unwrap()).await;
            assert!(!res.ok);
            assert!(res.error.as_deref().unwrap().contains("no EIS absolute pointer device advertises a region"));
            std::thread::spawn(move || drop(exec)).join().unwrap();
            let _ = server.finish();
        }
        {
            let (stream, server) = MockEisServer::spawn_custom(false, MockKeymap::None, vec![None]);
            let exec = eis_executor(stream, wayland_display());
            let res = exec.execute("m0", &parse_dsl_line("move 20,20").unwrap()).await;
            assert!(!res.ok);
            assert!(res.error.as_deref().unwrap().contains("no EIS absolute pointer device advertises a region"));
            std::thread::spawn(move || drop(exec)).join().unwrap();
            let _ = server.finish();
        }

        // 2. Two absolute pointer devices with identical ambiguous regions reject absolute motion.
        {
            let (stream, server) =
                MockEisServer::spawn(false, false, vec![(100, 50, 1920, 1080), (100, 50, 1920, 1080)]);
            let exec = eis_executor(stream, wayland_display());
            let res = exec.execute("m1", &parse_dsl_line("move 20,20").unwrap()).await;
            assert!(!res.ok);
            assert!(res.error.as_deref().unwrap().contains("ambiguously"));
            std::thread::spawn(move || drop(exec)).join().unwrap();
            let _ = server.finish();
        }

        // 3. Hotplugging a new absolute pointer device invalidates cached output mapping.
        {
            let (stream, server) = MockEisServer::spawn(false, false, vec![(100, 50, 1920, 1080)]);
            let exec = eis_executor(stream, wayland_display());
            assert!(exec.execute("m1", &parse_dsl_line("move 10,10").unwrap()).await.ok);

            server.actions_tx.send(ServerAction::ReplaceAbsPointer((100, 50, 1920, 1080))).unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;

            let res = exec.execute("m2", &parse_dsl_line("move 20,20").unwrap()).await;
            assert!(!res.ok);
            assert!(res.error.as_deref().unwrap().contains("layout changed after startup"));
            std::thread::spawn(move || drop(exec)).join().unwrap();
            let _ = server.finish();
        }

        // 4. Disconnected EIS server returns disconnect reason and explanation.
        {
            let (stream, server) = MockEisServer::spawn(false, false, vec![(100, 50, 1920, 1080)]);
            let exec = eis_executor(stream, wayland_display());
            assert!(exec.execute("m1", &parse_dsl_line("move 10,10").unwrap()).await.ok);

            server.actions_tx.send(ServerAction::Disconnect("session revoked")).unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;

            let res = exec.execute("m2", &parse_dsl_line("click").unwrap()).await;
            assert!(!res.ok);
            let err = res.error.as_deref().unwrap();
            assert!(err.contains("EIS connection disconnected"), "got: {err}");
            assert!(err.contains("session revoked"), "got: {err}");
            std::thread::spawn(move || drop(exec)).join().unwrap();
            let _ = server.finish();
        }
    }
}
