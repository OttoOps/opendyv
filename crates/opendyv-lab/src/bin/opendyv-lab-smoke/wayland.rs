use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Write as _;
use std::os::fd::AsFd;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use opendyv_platform::{DisplayCoordinateSpace, DisplayServer};
use serde_json::Value;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_pointer::{Axis, AxisSource, ButtonState};
use wayland_client::protocol::{wl_registry, wl_seat::WlSeat};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

use crate::capture::parse_ppm;
use crate::expect::{Injector, LogTail};
use crate::supervisor::{Supervisor, deadline};
use crate::{Context, DisplayProbe, HEIGHT, WIDTH, check_capture, expect, probe_capture_error, probe_displays};

const PORTAL_TOOL: Duration = Duration::from_secs(30);
const OUTPUT: &str = "HEADLESS-1";
const SECONDARY_OUTPUT: &str = "HEADLESS-2";
const SECONDARY_PHYSICAL_WIDTH: u32 = 2560;
const SECONDARY_PHYSICAL_HEIGHT: u32 = 1440;
const SECONDARY_SCALE: f32 = 2.0;
const SECONDARY_LOGICAL_WIDTH: u32 = 1280;
const SECONDARY_LOGICAL_HEIGHT: u32 = 720;
const SECONDARY_X: i32 = 1280;
const SECONDARY_Y: i32 = 0;
const KEY_A: u32 = 30;
const KEY_LEFTSHIFT: u32 = 42;
const BTN_LEFT: u32 = 0x110;
const SHIFT_MASK: u32 = 1;
const XKB_V1: u32 = 1;
const WHEEL_STEP: f64 = 15.0;

pub const TOOLS: &[&str] = &["sway", "swaymsg", "grim", "dbus-daemon", "dbus-send", "pipewire", "wireplumber"];

const KEYMAP: &str = r#"xkb_keymap {
    xkb_keycodes "opendyv-lab" {
        minimum = 8;
        maximum = 255;
        <AC01> = 38;
        <LFSH> = 50;
    };
    xkb_types "opendyv-lab" { include "complete" };
    xkb_compatibility "opendyv-lab" { include "complete" };
    xkb_symbols "opendyv-lab" {
        key <AC01> { [ a, A ] };
        key <LFSH> { [ Shift_L ] };
        modifier_map Shift { <LFSH> };
    };
};
"#;

pub fn run(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
    let runtime = PathBuf::from(supervisor.env("XDG_RUNTIME_DIR").context("no XDG_RUNTIME_DIR")?);
    let config_home = PathBuf::from(supervisor.env("XDG_CONFIG_HOME").context("no XDG_CONFIG_HOME")?);
    supervisor.set_env("XDG_SESSION_TYPE", "wayland");
    supervisor.set_env("XDG_CURRENT_DESKTOP", "sway");

    let sway_config = supervisor.dir().join("sway.conf");
    fs::write(&sway_config, sway_config_text())?;
    supervisor.start_with(
        "sway",
        "sway",
        [OsStr::new("--unsupported-gpu"), OsStr::new("--config"), sway_config.as_os_str()],
        &[("WLR_BACKENDS", "headless"), ("WLR_LIBINPUT_NO_DEVICES", "1"), ("WLR_RENDERER", "pixman")],
        None,
    )?;
    let (display, ipc) = supervisor.wait_for(context.timeout, "sway's Wayland and IPC sockets", |_, _| {
        Ok(find_socket(&runtime, is_wayland_socket).zip(find_socket(&runtime, is_sway_ipc)))
    })?;
    supervisor.set_env("WAYLAND_DISPLAY", &display);
    supervisor.set_env("SWAYSOCK", runtime.join(&ipc));
    supervisor.wait_for(context.timeout, "the headless output at 1280x720", |supervisor, until| {
        let output = supervisor.try_run("swaymsg", ["--raw", "--type", "get_outputs"], until)?;
        Ok((output.success() && output_ready(&output.stdout)).then_some(()))
    })?;
    (context.say)(&format!("session: sway (headless, pixman) on {display}, output {OUTPUT} {WIDTH}x{HEIGHT} scale 1"));

    if supervisor.env("DISPLAY").is_some() {
        bail!("pure Wayland lab session must have $DISPLAY unset");
    }
    let single_probe = probe_displays(supervisor, deadline(context.timeout)?)?;
    supervisor.check_daemons()?;
    verify_single_wayland_probe(&single_probe)?;
    (context.say)(&format!(
        "display discovery (wayland, DISPLAY unset): {} {}x{} @ {},{} scale={} primary={}",
        single_probe.primary.name,
        single_probe.primary.width,
        single_probe.primary.height,
        single_probe.primary.x,
        single_probe.primary.y,
        single_probe.primary.scale_factor,
        single_probe.primary.is_primary,
    ));

    let mut input = InputWorker::connect(supervisor, runtime.join(&display), context.timeout)?;
    (context.say)("session: virtual pointer and keyboard attached to seat0");

    start_portal_stack(supervisor, context, &runtime, &config_home)?;

    let log_path = supervisor.dir().join("lab-wayland.jsonl");
    let mut log = LogTail::new(&log_path);
    supervisor.start(
        "opendyv-lab",
        context.lab_bin,
        [OsStr::new("--backend"), OsStr::new("wayland"), OsStr::new("--log"), log_path.as_os_str()],
    )?;
    let presented = expect::presented(supervisor, &mut log, context.timeout, (WIDTH, HEIGHT))?;
    (context.say)(&format!("opendyv-lab presented {WIDTH}x{HEIGHT} at scale 1 after {} ms", presented.t_us / 1000));

    supervisor.wait_for(context.timeout, "the lab window to be focused and fullscreen", |supervisor, until| {
        let tree = supervisor.try_run("swaymsg", ["--raw", "--type", "get_tree"], until)?;
        Ok((tree.success() && focused_fullscreen_lab(&tree.stdout)).then_some(()))
    })?;
    (context.say)(&format!("window \"opendyv-lab\" is focused and fullscreen at 0,0 {WIDTH}x{HEIGHT}"));

    let capture = supervisor.dir().join("capture-wayland.ppm");
    let comparison = check_capture(supervisor, context, &capture, |supervisor, until| {
        supervisor.run("grim", [OsStr::new("-t"), OsStr::new("ppm"), capture.as_os_str()], until)?;
        parse_ppm(&fs::read(&capture)?)
    })?;
    (context.say)(&format!("capture (grim, wlr-screencopy): {comparison}"));

    expect::input_round(supervisor, &mut log, &mut input, context.timeout, context.say)?;

    verify_multi_output_hidpi_discovery(supervisor, context)?;

    let capture_err = probe_capture_error(supervisor, deadline(context.timeout)?)?;
    supervisor.check_daemons()?;
    if !capture_err.to_lowercase().contains("wayland") || !capture_err.contains("$DISPLAY") {
        bail!("unexpected pure-Wayland capture error message: {capture_err}");
    }
    (context.say)("capture (H264ScreenCapturer pure Wayland): returned actionable error (Portal/PipeWire pending)");

    (context.gap)(
        "pixels are read through wlr-screencopy (grim); frames from the portal's PipeWire ScreenCast stream are not compared",
    );
    (context.gap)(
        "input goes through the wlroots virtual pointer and keyboard; /dev/uinput (ydotool) injection is not exercised",
    );
    Ok(())
}

fn verify_single_wayland_probe(probe: &DisplayProbe) -> Result<()> {
    if probe.display_server != DisplayServer::Wayland {
        bail!("expected DisplayServer::Wayland, got {:?}", probe.display_server);
    }
    if !probe.geometry_authoritative {
        bail!("expected authoritative single-output Wayland layout, got {probe:?}");
    }
    if probe.displays.len() != 1 {
        bail!("expected 1 Wayland display, got {}: {:?}", probe.displays.len(), probe.displays);
    }
    let primary = &probe.primary;
    if primary.name != OUTPUT
        || primary.width != WIDTH
        || primary.height != HEIGHT
        || primary.x != 0
        || primary.y != 0
        || (primary.scale_factor - 1.0).abs() > 1e-4
        || !primary.is_primary
    {
        bail!("unexpected Wayland primary display: {primary:?}");
    }
    Ok(())
}

fn verify_multi_output_hidpi_discovery(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
    supervisor.run("swaymsg", ["create_output"], deadline(context.timeout)?)?;
    let mode = format!("{SECONDARY_PHYSICAL_WIDTH}x{SECONDARY_PHYSICAL_HEIGHT}");
    let pos_x = SECONDARY_X.to_string();
    let pos_y = SECONDARY_Y.to_string();
    let scale = format!("{}", SECONDARY_SCALE as u32);
    supervisor.run(
        "swaymsg",
        [
            "output",
            SECONDARY_OUTPUT,
            "mode",
            mode.as_str(),
            "position",
            pos_x.as_str(),
            pos_y.as_str(),
            "scale",
            scale.as_str(),
        ],
        deadline(context.timeout)?,
    )?;
    supervisor.wait_for(context.timeout, "the second headless output at 2560x1440 scale 2", |supervisor, until| {
        let output = supervisor.try_run("swaymsg", ["--raw", "--type", "get_outputs"], until)?;
        Ok((output.success() && multi_output_ready(&output.stdout)).then_some(()))
    })?;

    let probe = probe_displays(supervisor, deadline(context.timeout)?)?;
    supervisor.check_daemons()?;
    verify_multi_wayland_probe(&probe)?;
    (context.say)(&format!(
        "display discovery (wayland multi-output + HiDPI): {OUTPUT} {WIDTH}x{HEIGHT}@0,0 scale=1 primary=true; \
         {SECONDARY_OUTPUT} {SECONDARY_LOGICAL_WIDTH}x{SECONDARY_LOGICAL_HEIGHT}@{SECONDARY_X},{SECONDARY_Y} \
         scale={} physical={SECONDARY_PHYSICAL_WIDTH}x{SECONDARY_PHYSICAL_HEIGHT} primary=false",
        SECONDARY_SCALE as u32
    ));
    Ok(())
}

fn verify_multi_wayland_probe(probe: &DisplayProbe) -> Result<()> {
    if probe.display_server != DisplayServer::Wayland {
        bail!("expected DisplayServer::Wayland, got {:?}", probe.display_server);
    }
    if !probe.geometry_authoritative {
        bail!("expected authoritative xdg-output geometry on multi-output Wayland probe: {probe:?}");
    }
    if probe.displays.len() != 2 {
        bail!("expected 2 Wayland displays, got {}: {:?}", probe.displays.len(), probe.displays);
    }
    let first = probe
        .displays
        .iter()
        .find(|d| d.name == OUTPUT)
        .with_context(|| format!("missing {OUTPUT} in {:?}", probe.displays))?;
    let second = probe
        .displays
        .iter()
        .find(|d| d.name == SECONDARY_OUTPUT)
        .with_context(|| format!("missing {SECONDARY_OUTPUT} in {:?}", probe.displays))?;

    if first.x != 0
        || first.y != 0
        || first.width != WIDTH
        || first.height != HEIGHT
        || (first.scale_factor - 1.0).abs() > 1e-4
        || !first.is_primary
        || probe.primary.name != OUTPUT
    {
        bail!("unexpected primary output in multi-monitor Wayland probe: first={first:?}, primary={:?}", probe.primary);
    }
    let space = probe.coordinate_space;
    if space != DisplayCoordinateSpace::Logical {
        bail!("expected DisplayCoordinateSpace::Logical in Wayland probe, got {space:?}");
    }
    if second.x != SECONDARY_X
        || second.y != SECONDARY_Y
        || second.width != SECONDARY_LOGICAL_WIDTH
        || second.height != SECONDARY_LOGICAL_HEIGHT
        || (second.scale_factor - SECONDARY_SCALE).abs() > 1e-4
        || second.is_primary
        || second.physical_size_in(space) != (SECONDARY_PHYSICAL_WIDTH, SECONDARY_PHYSICAL_HEIGHT)
    {
        bail!("unexpected secondary HiDPI output in multi-monitor Wayland probe: {second:?}");
    }
    let expected_center =
        (SECONDARY_X + SECONDARY_LOGICAL_WIDTH as i32 / 2, SECONDARY_Y + SECONDARY_LOGICAL_HEIGHT as i32 / 2);
    let expected_edge =
        (SECONDARY_X + SECONDARY_LOGICAL_WIDTH as i32 - 1, SECONDARY_Y + SECONDARY_LOGICAL_HEIGHT as i32 - 1);
    if second.resolve_point(0.5, 0.5, Some(true)) != expected_center
        || second.resolve_point(1.0, 1.0, Some(true)) != expected_edge
        || second.resolve_frame_point(
            f64::from(SECONDARY_PHYSICAL_WIDTH) / 2.0,
            f64::from(SECONDARY_PHYSICAL_HEIGHT) / 2.0,
            SECONDARY_PHYSICAL_WIDTH,
            SECONDARY_PHYSICAL_HEIGHT,
        ) != expected_center
    {
        bail!("unexpected HiDPI multi-monitor coordinate mapping on {second:?}");
    }
    Ok(())
}

fn sway_config_text() -> String {
    format!(
        "output {OUTPUT} mode {WIDTH}x{HEIGHT} position 0 0 scale 1\n\
         xwayland disable\n\
         default_border none\n\
         default_floating_border none\n\
         focus_follows_mouse no\n"
    )
}

fn start_portal_stack(
    supervisor: &mut Supervisor,
    context: &Context,
    runtime: &Path,
    config_home: &Path,
) -> Result<()> {
    let wlr = config_home.join("xdg-desktop-portal-wlr");
    fs::create_dir_all(&wlr)?;
    fs::write(wlr.join("config"), format!("[screencast]\noutput_name={OUTPUT}\nchooser_type=none\n"))?;
    let portals = config_home.join("xdg-desktop-portal");
    fs::create_dir_all(&portals)?;
    fs::write(
        portals.join("sway-portals.conf"),
        "[preferred]\ndefault=wlr\norg.freedesktop.impl.portal.ScreenCast=wlr\norg.freedesktop.impl.portal.Screenshot=wlr\n",
    )?;

    let bus = runtime.join("bus");
    let address = format!("--address=unix:path={}", bus.display());
    supervisor.start(
        "dbus-daemon",
        "dbus-daemon",
        ["--session", "--nofork", "--nopidfile", "--nosyslog", address.as_str()],
    )?;
    supervisor.wait_for(context.timeout, "the session bus socket", |_, _| Ok(is_socket(&bus).then_some(())))?;

    supervisor.start("pipewire", "pipewire", std::iter::empty::<&str>())?;
    let pipewire = runtime.join("pipewire-0");
    supervisor.wait_for(context.timeout, "the PipeWire socket", |_, _| Ok(is_socket(&pipewire).then_some(())))?;
    keep_wireplumber_off_devices(config_home)?;
    supervisor.start("wireplumber", "wireplumber", std::iter::empty::<&str>())?;

    let reply = supervisor.run(
        "dbus-send",
        [
            "--session",
            "--print-reply=literal",
            "--reply-timeout=25000",
            "--dest=org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.DBus.Properties.Get",
            "string:org.freedesktop.portal.ScreenCast",
            "string:version",
        ],
        crate::supervisor::deadline(PORTAL_TOOL.min(context.timeout))?,
    )?;
    let version = reply.stdout_text().split_whitespace().last().unwrap_or_default().to_owned();
    (context.say)(&format!(
        "session: private D-Bus, PipeWire with WirePlumber, portal ScreenCast v{version} (xdg-desktop-portal-wlr)"
    ));
    Ok(())
}

fn keep_wireplumber_off_devices(config_home: &Path) -> Result<()> {
    let config = config_home.join("wireplumber");
    for (dir, text) in [
        (
            "main.lua.d",
            "alsa_monitor.enabled = false\nv4l2_monitor.enabled = false\nlibcamera_monitor.enabled = false\n",
        ),
        ("bluetooth.lua.d", "bluez_monitor.enabled = false\nbluez_midi_monitor.enabled = false\n"),
    ] {
        fs::create_dir_all(config.join(dir))?;
        fs::write(config.join(dir).join("51-opendyv-lab.lua"), text)?;
    }
    fs::create_dir_all(config.join("wireplumber.conf.d"))?;
    fs::write(
        config.join("wireplumber.conf.d").join("51-opendyv-lab.conf"),
        "wireplumber.profiles = {\n  main = {\n    monitor.alsa = disabled\n    monitor.alsa-midi = disabled\n    \
         monitor.bluez = disabled\n    monitor.bluez-midi = disabled\n    monitor.v4l2 = disabled\n    \
         monitor.libcamera = disabled\n  }\n}\n",
    )?;
    Ok(())
}

fn find_socket(dir: &Path, wanted: impl Fn(&str) -> bool) -> Option<String> {
    fs::read_dir(dir).ok()?.flatten().find_map(|entry| {
        let name = entry.file_name().into_string().ok()?;
        (wanted(&name) && entry.file_type().ok()?.is_socket()).then_some(name)
    })
}

fn is_socket(path: &Path) -> bool {
    fs::metadata(path).map(|metadata| metadata.file_type().is_socket()).unwrap_or(false)
}

fn is_wayland_socket(name: &str) -> bool {
    name.strip_prefix("wayland-").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn is_sway_ipc(name: &str) -> bool {
    name.starts_with("sway-ipc.") && name.ends_with(".sock")
}

fn output_ready(json: &[u8]) -> bool {
    let Ok(Value::Array(outputs)) = serde_json::from_slice(json) else { return false };
    outputs.iter().any(|output| {
        output["name"] == OUTPUT
            && output["current_mode"]["width"] == WIDTH
            && output["current_mode"]["height"] == HEIGHT
            && output["scale"].as_f64() == Some(1.0)
    })
}

fn multi_output_ready(json: &[u8]) -> bool {
    let Ok(Value::Array(outputs)) = serde_json::from_slice(json) else { return false };
    let has_first = outputs.iter().any(|output| {
        output["name"] == OUTPUT
            && output["current_mode"]["width"] == WIDTH
            && output["current_mode"]["height"] == HEIGHT
            && output["scale"].as_f64() == Some(1.0)
            && output["rect"]["x"] == 0
            && output["rect"]["y"] == 0
    });
    let has_second = outputs.iter().any(|output| {
        output["name"] == SECONDARY_OUTPUT
            && output["current_mode"]["width"] == SECONDARY_PHYSICAL_WIDTH
            && output["current_mode"]["height"] == SECONDARY_PHYSICAL_HEIGHT
            && output["scale"].as_f64() == Some(f64::from(SECONDARY_SCALE))
            && output["rect"]["x"] == SECONDARY_X
            && output["rect"]["y"] == SECONDARY_Y
            && output["rect"]["width"] == SECONDARY_LOGICAL_WIDTH
            && output["rect"]["height"] == SECONDARY_LOGICAL_HEIGHT
    });
    has_first && has_second
}

fn focused_fullscreen_lab(json: &[u8]) -> bool {
    fn find(node: &Value) -> bool {
        let rect = &node["rect"];
        let here = node["focused"] == true
            && node["name"] == "opendyv-lab"
            && node["fullscreen_mode"] == 1
            && rect["x"] == 0
            && rect["y"] == 0
            && rect["width"] == WIDTH
            && rect["height"] == HEIGHT;
        here || ["nodes", "floating_nodes"]
            .iter()
            .filter_map(|key| node[key].as_array())
            .any(|children| children.iter().any(find))
    }
    serde_json::from_slice(json).is_ok_and(|tree: Value| find(&tree))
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

struct VirtualInput {
    queue: EventQueue<Globals>,
    pointer: ZwlrVirtualPointerV1,
    keyboard: ZwpVirtualKeyboardV1,
    started: Instant,
}

impl VirtualInput {
    fn connect(socket: &Path, dir: &Path) -> Result<Self> {
        let stream = UnixStream::connect(socket).with_context(|| format!("cannot connect to {}", socket.display()))?;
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

        let path = dir.join("keymap.xkb");
        let mut file = File::create(&path)?;
        file.write_all(KEYMAP.as_bytes())?;
        file.write_all(&[0])?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let keymap = File::open(&path)?;
        keyboard.keymap(XKB_V1, keymap.as_fd(), KEYMAP.len() as u32 + 1);
        queue.roundtrip(&mut Globals).context("the compositor dropped the virtual input devices")?;
        Ok(Self { queue, pointer, keyboard, started: Instant::now() })
    }

    fn time(&self) -> u32 {
        self.started.elapsed().as_millis() as u32
    }

    fn sync(&mut self) -> Result<()> {
        self.queue.roundtrip(&mut Globals).context("lost the Wayland connection")?;
        Ok(())
    }

    fn key(&mut self, key: u32, pressed: bool) -> Result<()> {
        self.keyboard.key(self.time(), key, u32::from(pressed));
        self.sync()
    }

    fn modifiers(&mut self, depressed: u32) -> Result<()> {
        self.keyboard.modifiers(depressed, 0, 0, 0);
        self.sync()
    }

    fn pointer_to(&mut self, x: f64, y: f64) -> Result<()> {
        self.pointer.motion_absolute(self.time(), x as u32, y as u32, WIDTH, HEIGHT);
        self.pointer.frame();
        self.sync()
    }

    fn click_left(&mut self) -> Result<()> {
        for state in [ButtonState::Pressed, ButtonState::Released] {
            self.pointer.button(self.time(), BTN_LEFT, state);
            self.pointer.frame();
            self.sync()?;
        }
        Ok(())
    }

    fn wheel_up(&mut self) -> Result<()> {
        let time = self.time();
        self.pointer.axis_source(AxisSource::Wheel);
        self.pointer.axis_discrete(time, Axis::VerticalScroll, -WHEEL_STEP, -1);
        self.pointer.frame();
        self.sync()
    }

    fn tap_a(&mut self) -> Result<()> {
        self.key(KEY_A, true)?;
        self.key(KEY_A, false)
    }

    fn shift_tap_a(&mut self) -> Result<()> {
        self.key(KEY_LEFTSHIFT, true)?;
        self.modifiers(SHIFT_MASK)?;
        self.key(KEY_A, true)?;
        self.key(KEY_A, false)?;
        self.key(KEY_LEFTSHIFT, false)?;
        self.modifiers(0)
    }
}

type Action = Box<dyn FnOnce(&mut VirtualInput) -> Result<()> + Send>;

struct InputWorker {
    actions: Sender<Action>,
    replies: Receiver<Result<()>>,
    timeout: Duration,
}

impl InputWorker {
    fn connect(supervisor: &mut Supervisor, socket: PathBuf, timeout: Duration) -> Result<Self> {
        let dir = supervisor.dir().to_owned();
        let (actions, requests) = mpsc::channel::<Action>();
        let (responses, replies) = mpsc::channel();
        std::thread::Builder::new().name("wayland-input".into()).spawn(move || {
            let mut input = match VirtualInput::connect(&socket, &dir) {
                Ok(input) => input,
                Err(error) => {
                    let _ = responses.send(Err(error));
                    return;
                }
            };
            if responses.send(Ok(())).is_err() {
                return;
            }
            for request in requests {
                if responses.send(request(&mut input)).is_err() {
                    break;
                }
            }
        })?;
        let worker = Self { actions, replies, timeout };
        worker.wait(supervisor)?;
        Ok(worker)
    }

    fn wait(&self, supervisor: &mut Supervisor) -> Result<()> {
        supervisor.wait_for(self.timeout, "the Wayland input reply", |_, _| match self.replies.try_recv() {
            Ok(result) => result.map(Some),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => anyhow::bail!("Wayland input worker stopped"),
        })
    }

    fn send(&self, supervisor: &mut Supervisor, action: Action) -> Result<()> {
        self.actions.send(action).map_err(|_| anyhow::anyhow!("Wayland input worker stopped"))?;
        self.wait(supervisor)
    }
}

impl Injector for InputWorker {
    fn name(&self) -> &'static str {
        "wlroots virtual pointer and keyboard"
    }

    fn pointer_to(&mut self, supervisor: &mut Supervisor, x: f64, y: f64) -> Result<()> {
        self.send(supervisor, Box::new(move |input| input.pointer_to(x, y)))
    }

    fn click_left(&mut self, supervisor: &mut Supervisor) -> Result<()> {
        self.send(supervisor, Box::new(VirtualInput::click_left))
    }

    fn wheel_up(&mut self, supervisor: &mut Supervisor) -> Result<()> {
        self.send(supervisor, Box::new(VirtualInput::wheel_up))
    }

    fn tap_a(&mut self, supervisor: &mut Supervisor) -> Result<()> {
        self.send(supervisor, Box::new(VirtualInput::tap_a))
    }

    fn shift_tap_a(&mut self, supervisor: &mut Supervisor) -> Result<()> {
        self.send(supervisor, Box::new(VirtualInput::shift_tap_a))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_compositor_cannot_block_registry_timeout() {
        let dir = crate::TestDir::new();
        let mut supervisor = Supervisor::new(&dir, Default::default()).unwrap();
        let socket = dir.join("wayland-0");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let error = InputWorker::connect(&mut supervisor, socket, Duration::from_millis(100)).err().unwrap();
        assert!(error.to_string().contains("timed out"), "{error:#}");
        drop(listener);
    }

    #[test]
    fn socket_names_are_recognised() {
        assert!(is_wayland_socket("wayland-1"));
        assert!(!is_wayland_socket("wayland-1.lock"));
        assert!(!is_wayland_socket("wayland-"));
        assert!(is_sway_ipc("sway-ipc.1000.42.sock"));
        assert!(!is_sway_ipc("sway-ipc.1000.42"));
    }

    #[test]
    fn the_output_must_have_the_lab_mode_and_scale() {
        let outputs = |width: u32, scale: f64| {
            format!(r#"[{{"name":"{OUTPUT}","current_mode":{{"width":{width},"height":720}},"scale":{scale}}}]"#)
        };
        assert!(output_ready(outputs(1280, 1.0).as_bytes()));
        assert!(!output_ready(outputs(1920, 1.0).as_bytes()));
        assert!(!output_ready(outputs(1280, 2.0).as_bytes()));
        assert!(!output_ready(b"not json"));
    }

    #[test]
    fn multi_output_ready_checks_both_outputs_and_hidpi_geometry() {
        let valid = format!(
            r#"[
                {{"name":"{OUTPUT}","current_mode":{{"width":1280,"height":720}},"scale":1.0,"rect":{{"x":0,"y":0,"width":1280,"height":720}}}},
                {{"name":"{SECONDARY_OUTPUT}","current_mode":{{"width":2560,"height":1440}},"scale":2.0,"rect":{{"x":1280,"y":0,"width":1280,"height":720}}}}
            ]"#
        );
        assert!(multi_output_ready(valid.as_bytes()));
        assert!(!multi_output_ready(valid.replace("2.0", "1.0").as_bytes()));
        assert!(!multi_output_ready(valid.replace(r#""x":1280"#, r#""x":0"#).as_bytes()));
    }

    #[test]
    fn the_lab_window_must_be_focused_fullscreen_and_cover_the_output() {
        let tree = |focused: bool, mode: u8, width: u32| {
            format!(
                r#"{{"name":"root","nodes":[{{"name":"{OUTPUT}","nodes":[{{"name":"1","nodes":[],"floating_nodes":[
                {{"name":"opendyv-lab","focused":{focused},"fullscreen_mode":{mode},
                  "rect":{{"x":0,"y":0,"width":{width},"height":720}},"nodes":[]}}]}}]}}]}}"#
            )
        };
        assert!(focused_fullscreen_lab(tree(true, 1, 1280).as_bytes()));
        assert!(!focused_fullscreen_lab(tree(false, 1, 1280).as_bytes()));
        assert!(!focused_fullscreen_lab(tree(true, 0, 1280).as_bytes()));
        assert!(!focused_fullscreen_lab(tree(true, 1, 1000).as_bytes()));
    }
}
