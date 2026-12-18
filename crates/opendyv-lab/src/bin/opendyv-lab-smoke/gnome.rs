use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use dbus::arg::{PropMap, prop_cast};
use dbus::blocking::Connection;
use dbus::blocking::stdintf::org_freedesktop_dbus::RequestNameReply;
use dbus::channel::Channel;
use opendyv_lab::fiducial::Rgb;
use opendyv_platform::{
    AnnotationCapability, DesktopOverlay, DisplayCoordinateSpace, DisplayServer, OverlayState, list_displays_detailed,
    probe_screen_mask_tools,
};
use serde::{Deserialize, Serialize};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::{Connection as WaylandConnection, Dispatch, QueueHandle};

use crate::capture::{Frame, parse_png};
use crate::supervisor::{Supervisor, deadline, pause};
use crate::{Context, DisplayProbe, probe_displays};

mod live;

pub const TOOLS: &[&str] = &["gnome-shell", "Xwayland", "dbus-daemon", "gjs", "pipewire", "wireplumber"];

const WAYLAND_DISPLAY: &str = "opendyv-lab-display";
const PHYSICAL: (u32, u32) = (3840, 2160);
const SCALE: f64 = 1.25;
const LOGICAL: (u32, u32) = (3072, 1728);
const XWAYLAND: (u32, u32) = (6144, 3456);
const FILL: Rgb = Rgb::new(0x20, 0x40, 0x60);
const LAYER_SHELL: &str = "zwlr_layer_shell_v1";
const SHELL_SCRIPT: &str = include_str!("gnome/shell.js");
const TARGET_SCRIPT: &str = include_str!("gnome/target.js");
const PORTAL_SCRIPT: &str = include_str!("gnome/portal.js");
const PORTAL_FRONTEND: &str = "/usr/libexec/xdg-desktop-portal";
const PERMISSION_STORE: &str = "/usr/libexec/xdg-permission-store";
const PORTAL_BACKEND: &str = "opendyvlab";
const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const LAB: &str = "org.opendyv.LabShell";
const LAB_PATH: &str = "/org/opendyv/LabShell";
const DISPLAY_CONFIG: &str = "org.gnome.Mutter.DisplayConfig";
const DISPLAY_CONFIG_PATH: &str = "/org/gnome/Mutter/DisplayConfig";
const TEMPORARY: u32 = 1;
const SCREENSHOT: &str = "org.gnome.Shell.Screenshot";
const SCREENSHOT_PATH: &str = "/org/gnome/Shell/Screenshot";
const SCREENSHOT_CALLER: &str = "org.gnome.SettingsDaemon.MediaKeys";
const CALL: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_millis(250);
const MISMATCH_EXAMPLES: usize = 5;

type MonitorSpec = (String, String, String, String);
type Mode = (String, i32, i32, f64, f64, Vec<f64>, PropMap);
type Monitor = (MonitorSpec, Vec<Mode>, PropMap);
type LogicalMonitor = (i32, i32, f64, u32, bool, Vec<MonitorSpec>, PropMap);

#[derive(Debug, Deserialize)]
struct Shell {
    shell: String,
    display: Option<String>,
    xauthority: Option<String>,
    stage: (u32, u32),
    monitors: Vec<Area>,
    pointer: Option<(f64, f64)>,
    focus: Option<Window>,
}

#[derive(Debug, Deserialize)]
struct Area {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale: f64,
}

#[derive(Debug, Deserialize)]
struct Window {
    title: Option<String>,
    app_id: Option<String>,
    client: String,
    fullscreen: bool,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    pid: i32,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "event", rename = "size")]
struct TargetSize {
    width: u32,
    height: u32,
    scale: f64,
    fullscreen: bool,
    wayland: bool,
    pointer: bool,
}

#[derive(Debug)]
struct Layout {
    serial: u32,
    connector: String,
    mode: String,
    physical: (u32, u32),
    scale: f64,
}

#[derive(Debug, Serialize, Deserialize)]
struct OverlayProbe {
    globals: Vec<String>,
    backend: Option<String>,
    refusal: Option<String>,
    mask_tools: AnnotationCapability,
}

pub fn run(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
    let runtime = PathBuf::from(supervisor.env("XDG_RUNTIME_DIR").context("no XDG_RUNTIME_DIR")?);
    for (key, value) in [
        ("XDG_SESSION_TYPE", "wayland"),
        ("XDG_CURRENT_DESKTOP", "GNOME"),
        ("GSETTINGS_BACKEND", "memory"),
        ("GIO_USE_VFS", "local"),
        ("NO_AT_BRIDGE", "1"),
        ("GTK_A11Y", "none"),
    ] {
        supervisor.set_env(key, value);
    }
    let bus = start_buses(supervisor, context, &runtime)?;
    let claimed =
        bus.request_name(SCREENSHOT_CALLER, false, false, true).context("cannot claim the screenshot caller name")?;
    ensure!(claimed == RequestNameReply::PrimaryOwner, "the private bus already has an owner for {SCREENSHOT_CALLER}");

    let shell_pid = start_shell(supervisor, context, &bus)?;
    let (scaled, connector) = scale(supervisor, context, &bus)?;
    check_overlay(supervisor, context)?;
    let displays = check_xwayland(supervisor, context, &scaled, shell_pid)?;
    check_xwayland_overlay(supervisor, context)?;
    check_wayland(supervisor, context)?;
    let portal_log = start_portal(supervisor, context, &bus, &runtime, &connector)?;
    let target_pid = start_target(supervisor, context, &bus)?;

    let capture = supervisor.dir().join("capture-gnome-baseline.png");
    let frame = baseline(supervisor, context, &bus, &capture)?;
    (context.say)(&format!(
        "capture (Shell.Screenshot): {}x{}, every pixel shows the target fill #{:02x}{:02x}{:02x}",
        frame.width, frame.height, FILL.r, FILL.g, FILL.b
    ));

    live::doctor(supervisor, context)?;
    live::picker_fallback(supervisor, context)?;
    let target_log = supervisor.dir().join("gnome-target.jsonl");
    let desktop = live::Desktop { bus: &bus, baseline: &frame, target_log: &target_log, target_pid };
    live::overlay(supervisor, context, &desktop)?;
    live::missing_backend(supervisor, context, &desktop)?;
    live::portal_closed(supervisor, context, &portal_log)?;

    let devices = devices()?;
    let host: Vec<_> = devices.iter().filter(|path| touches_host(path)).collect();
    ensure!(host.is_empty(), "the session holds host input or display devices open: {host:?}");
    let opened: Vec<_> = devices.iter().map(|path| path.display().to_string()).collect();
    (context.say)(&format!(
        "isolation: no session process holds an input or KMS device open; devices: {}",
        if opened.is_empty() { "none (software rendering)".to_owned() } else { opened.join(", ") }
    ));

    supervisor.kill_daemon(target_pid, deadline(context.timeout)?)?;
    stop_shell(supervisor, context, shell_pid, &displays)?;
    (context.say)(
        "coverage: GNOME Shell (Mutter) at 125% with the xwayland overlay, checked on the screen and in the video",
    );
    Ok(())
}

fn start_shell(supervisor: &mut Supervisor, context: &Context, bus: &Connection) -> Result<i32> {
    let script = supervisor.dir().join("gnome-shell-lab.js");
    fs::write(&script, SHELL_SCRIPT)?;
    let mode = format!("{}x{}", PHYSICAL.0, PHYSICAL.1);
    let pid = supervisor.start(
        "gnome-shell",
        "gnome-shell",
        [
            OsStr::new("--headless"),
            OsStr::new("--wayland"),
            OsStr::new("--virtual-monitor"),
            OsStr::new(&mode),
            OsStr::new("--wayland-display"),
            OsStr::new(WAYLAND_DISPLAY),
            OsStr::new("--automation-script"),
            script.as_os_str(),
        ],
    )?;
    supervisor.after_shutdown(move || remove_stale_xwayland(Path::new("/tmp"), pid));
    let started = supervisor.wait_for(context.timeout, "GNOME Shell to run the lab script", |_, _| describe(bus))?;
    supervisor.set_env("WAYLAND_DISPLAY", WAYLAND_DISPLAY);
    ensure!(
        started.stage == PHYSICAL && started.monitors.len() == 1,
        "expected one {}x{} virtual monitor, got {started:?}",
        PHYSICAL.0,
        PHYSICAL.1
    );
    let pointer = started.pointer.context("the lab script has no virtual pointer")?;
    (context.say)(&format!(
        "session: GNOME Shell {} (Mutter, headless) on {WAYLAND_DISPLAY}, virtual monitor {}x{}, virtual pointer at {:.0},{:.0}",
        started.shell, PHYSICAL.0, PHYSICAL.1, pointer.0, pointer.1
    ));
    Ok(pid)
}

fn scale(supervisor: &mut Supervisor, context: &Context, bus: &Connection) -> Result<(Shell, String)> {
    let before = layout(bus)?;
    ensure!(before.physical == PHYSICAL, "unexpected virtual monitor mode: {before:?}");
    apply_scale(bus, &before)?;
    let scaled = supervisor.wait_for(context.timeout, "the 1.25 scale to apply", |_, _| {
        Ok(describe(bus)?.filter(|shell| {
            shell.stage == LOGICAL && shell.monitors.first().is_some_and(|m| (m.scale - SCALE).abs() < 1e-6)
        }))
    })?;
    let after = layout(bus)?;
    ensure!(
        after.physical == PHYSICAL && (after.scale - SCALE).abs() < 1e-6,
        "DisplayConfig reports {after:?} after applying scale {SCALE}"
    );
    let area = &scaled.monitors[0];
    ensure!((area.x, area.y, area.width, area.height) == (0, 0, LOGICAL.0, LOGICAL.1), "unexpected monitor {area:?}");
    (context.say)(&format!(
        "scaling: DisplayConfig applied temporary scale {SCALE} to {} ({}): logical {}x{}, physical {}x{}",
        after.connector, after.mode, LOGICAL.0, LOGICAL.1, after.physical.0, after.physical.1
    ));
    Ok((scaled, after.connector))
}

fn check_overlay(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
    let overlay = probe_overlay(supervisor, context)?;
    ensure!(
        !overlay.globals.iter().any(|global| global == LAYER_SHELL),
        "GNOME offers {LAYER_SHELL}, which the lab expects to be absent"
    );
    ensure!(overlay.globals.iter().any(|global| global == "xdg_wm_base"), "GNOME offers no xdg_wm_base");
    (context.say)(&format!("wayland: {} globals, {LAYER_SHELL} absent", overlay.globals.len()));
    let (None, Some(reason)) = (&overlay.backend, &overlay.refusal) else {
        bail!("expected the desktop overlay to refuse GNOME without XWayland, got {overlay:?}");
    };
    ensure!(reason.contains("no wlr-layer-shell"), "unexpected overlay refusal on GNOME: {reason}");
    (context.say)(&format!("overlay backend without XWayland: none ({reason})"));
    check_mask_tools(context, &overlay)
}

fn check_mask_tools(context: &Context, overlay: &OverlayProbe) -> Result<()> {
    let AnnotationCapability::Unavailable { reason } = &overlay.mask_tools else {
        bail!("expected GNOME to refuse the on-screen mask tools, got {:?}", overlay.mask_tools);
    };
    ensure!(reason.contains("GNOME"), "the mask tools refusal does not name GNOME: {reason}");
    (context.say)(&format!("on-screen mask tools: hidden ({reason})"));
    Ok(())
}

fn check_xwayland_overlay(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
    let overlay = probe_overlay(supervisor, context)?;
    ensure!(
        overlay.backend.as_deref() == Some("xwayland") && overlay.refusal.is_none(),
        "expected the desktop overlay to open on XWayland, got {overlay:?}"
    );
    (context.say)("overlay backend: xwayland (a click-through override-redirect window on XWayland)");
    check_mask_tools(context, &overlay)
}

fn start_portal(
    supervisor: &mut Supervisor,
    context: &Context,
    bus: &Connection,
    runtime: &Path,
    connector: &str,
) -> Result<PathBuf> {
    for program in [PORTAL_FRONTEND, PERMISSION_STORE] {
        ensure!(Path::new(program).is_file(), "missing {program}; install it with lab/install-deps.sh gnome");
    }
    let config_home = PathBuf::from(supervisor.env("XDG_CONFIG_HOME").context("no XDG_CONFIG_HOME")?);
    crate::wayland::keep_wireplumber_off_devices(&config_home)?;
    supervisor.start("pipewire", "pipewire", std::iter::empty::<&str>())?;
    let socket = runtime.join("pipewire-0");
    supervisor
        .wait_for(context.timeout, "the PipeWire socket", |_, _| Ok(fs::metadata(&socket).is_ok().then_some(())))?;
    supervisor.start("wireplumber", "wireplumber", std::iter::empty::<&str>())?;
    supervisor.start("permission-store", PERMISSION_STORE, ["--replace"])?;

    let script = supervisor.dir().join("gnome-portal.js");
    fs::write(&script, PORTAL_SCRIPT)?;
    let log = supervisor.dir().join("gnome-portal.jsonl");
    supervisor.start(
        "lab-portal",
        "gjs",
        [OsStr::new("-m"), script.as_os_str(), OsStr::new(connector), log.as_os_str()],
    )?;
    supervisor.wait_for(context.timeout, "the lab portal backend", |_, _| {
        Ok(fs::read_to_string(&log).is_ok_and(|text| text.contains(r#""event":"ready""#)).then_some(()))
    })?;
    let portals = supervisor.dir().join("portals");
    fs::create_dir_all(&portals)?;
    fs::write(portals.join(format!("{PORTAL_BACKEND}.portal")), portal_file())?;
    fs::write(portals.join("gnome-portals.conf"), portals_conf())?;
    let dir = portals.to_str().context("the portal directory is not UTF-8")?;
    supervisor.start_with(
        "xdg-desktop-portal",
        PORTAL_FRONTEND,
        std::iter::empty::<&str>(),
        &[("XDG_DESKTOP_PORTAL_DIR", dir)],
        None,
    )?;
    let version = |iface: &str, property: &str| -> Result<Option<u32>> {
        use dbus::blocking::stdintf::org_freedesktop_dbus::Properties;
        match bus.with_proxy(PORTAL, PORTAL_PATH, CALL).get::<u32>(iface, property) {
            Ok(value) => Ok(Some(value)),
            Err(error)
                if matches!(
                    error.name(),
                    Some("org.freedesktop.DBus.Error.ServiceUnknown" | "org.freedesktop.DBus.Error.InvalidArgs")
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error).with_context(|| format!("cannot read {iface}.{property}")),
        }
    };
    let cast = supervisor.wait_for(context.timeout, "the ScreenCast portal", |_, _| {
        version("org.freedesktop.portal.ScreenCast", "version")
    })?;
    let desktop = version("org.freedesktop.portal.RemoteDesktop", "version")?.context("no RemoteDesktop portal")?;
    let devices =
        version("org.freedesktop.portal.RemoteDesktop", "AvailableDeviceTypes")?.context("no RemoteDesktop devices")?;
    ensure!(
        cast >= 4 && desktop >= 2 && devices & 3 == 3,
        "unexpected portal: ScreenCast v{cast}, RemoteDesktop v{desktop} devices {devices}"
    );
    (context.say)(&format!(
        "portal: xdg-desktop-portal ScreenCast v{cast} and RemoteDesktop v{desktop} (pointer and keyboard) from a lab \
         backend over Mutter's ScreenCast and RemoteDesktop on {connector}, PipeWire with WirePlumber, no consent dialog"
    ));
    Ok(log)
}

fn portal_file() -> String {
    format!(
        "[portal]\nDBusName=org.freedesktop.impl.portal.desktop.{PORTAL_BACKEND}\n\
         Interfaces=org.freedesktop.impl.portal.ScreenCast;org.freedesktop.impl.portal.RemoteDesktop;\n"
    )
}

fn portals_conf() -> String {
    format!(
        "[preferred]\ndefault=none\norg.freedesktop.impl.portal.ScreenCast={PORTAL_BACKEND}\n\
         org.freedesktop.impl.portal.RemoteDesktop={PORTAL_BACKEND}\n"
    )
}

fn check_wayland(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
    let wayland = probe_displays(supervisor, deadline(context.timeout)?)?;
    let primary = &wayland.primary;
    ensure!(
        wayland.display_server == DisplayServer::Wayland
            && wayland.coordinate_space == DisplayCoordinateSpace::Logical
            && wayland.displays.len() == 1
            && (primary.x, primary.y, primary.width, primary.height) == (0, 0, LOGICAL.0, LOGICAL.1)
            && (f64::from(primary.scale_factor) - SCALE).abs() < 1e-6
            && wayland.portal_input_authoritative,
        "unexpected Wayland display discovery beside Xwayland: {wayland:?}"
    );
    let x11_input = if wayland.geometry_authoritative { "and" } else { "but not" };
    (context.say)(&format!(
        "display discovery (wayland beside Xwayland): {} {}x{} @ {},{} scale={} {:?}, authoritative for portal input {x11_input} for X11-coordinate input",
        primary.name,
        primary.width,
        primary.height,
        primary.x,
        primary.y,
        primary.scale_factor,
        wayland.coordinate_space
    ));
    Ok(())
}

fn check_xwayland(
    supervisor: &mut Supervisor,
    context: &Context,
    shell: &Shell,
    shell_pid: i32,
) -> Result<BTreeSet<u32>> {
    let display = shell.display.clone().filter(|d| !d.is_empty()).context("GNOME Shell started no XWayland")?;
    let xauthority = shell.xauthority.clone().context("XWayland has no XAUTHORITY")?;
    let locked = xwayland_displays(Path::new("/tmp"), shell_pid)?;
    ensure!(
        display.strip_prefix(':').and_then(|n| n.parse().ok()).is_some_and(|n: u32| locked.contains(&n)),
        "XWayland display {display} is not locked by gnome-shell (locks: {locked:?})"
    );
    supervisor.set_env("DISPLAY", &display);
    supervisor.set_env("XAUTHORITY", &xauthority);
    let x11 = probe_randr(supervisor, context)?;
    ensure!(
        x11.display_server == DisplayServer::X11
            && x11.coordinate_space == DisplayCoordinateSpace::Physical
            && x11.geometry_authoritative
            && x11.displays.len() == 1
            && (x11.primary.width, x11.primary.height) == XWAYLAND
            && (x11.primary.x, x11.primary.y) == (0, 0),
        "unexpected XWayland RandR geometry: {x11:?}"
    );
    (context.say)(&format!(
        "xwayland: {display} present, RandR {} {}x{} @ {},{}",
        x11.primary.name, x11.primary.width, x11.primary.height, x11.primary.x, x11.primary.y
    ));
    Ok(locked)
}

fn stop_shell(supervisor: &mut Supervisor, context: &Context, pid: i32, displays: &BTreeSet<u32>) -> Result<()> {
    let shell = supervisor.expect_daemon_exit(pid)?;
    shell.terminate()?;
    supervisor.finish_expected_daemon(shell, deadline(context.timeout)?)?;
    let left = xwayland_displays(Path::new("/tmp"), pid)?;
    ensure!(left.is_empty(), "GNOME Shell left XWayland displays {left:?} behind");
    for n in displays {
        let socket = PathBuf::from(format!("/tmp/.X11-unix/X{n}"));
        ensure!(!socket.exists(), "GNOME Shell left {} behind", socket.display());
    }
    (context.say)(&format!("shutdown: GNOME Shell exited and removed XWayland displays {displays:?}"));
    Ok(())
}

fn start_buses(supervisor: &mut Supervisor, context: &Context, runtime: &Path) -> Result<Connection> {
    let mut session = None;
    for (kind, socket, variable) in [
        ("session", runtime.join("bus"), "DBUS_SESSION_BUS_ADDRESS"),
        ("system", runtime.join("system-bus"), "DBUS_SYSTEM_BUS_ADDRESS"),
    ] {
        let config = supervisor.dir().join(format!("dbus-{kind}.conf"));
        fs::write(&config, bus_config(kind, &socket))?;
        let flag = format!("--config-file={}", config.display());
        supervisor.start(
            &format!("dbus-{kind}"),
            "dbus-daemon",
            ["--nofork", "--nopidfile", "--nosyslog", flag.as_str()],
        )?;
        supervisor.wait_for(context.timeout, &format!("the private {kind} bus"), |_, _| {
            Ok(fs::metadata(&socket).is_ok().then_some(()))
        })?;
        let address = format!("unix:path={}", socket.display());
        supervisor.set_env(variable, &address);
        session.get_or_insert(address);
    }
    let address = session.context("no session bus")?;
    let mut channel = Channel::open_private(&address).context("cannot connect to the private session bus")?;
    channel.register().context("cannot register on the private session bus")?;
    (context.say)("session: private session and system buses with no service directories");
    Ok(Connection::from(channel))
}

fn bus_config(kind: &str, socket: &Path) -> String {
    format!(
        r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>{kind}</type>
  <listen>unix:path={}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
        socket.display()
    )
}

fn describe(bus: &Connection) -> Result<Option<Shell>> {
    let proxy = bus.with_proxy(LAB, LAB_PATH, CALL);
    match proxy.method_call::<(String,), _, _, _>(LAB, "Describe", ()) {
        Ok((json,)) => Ok(Some(serde_json::from_str(&json).with_context(|| format!("cannot parse {json}"))?)),
        Err(error) if matches!(error.name(), Some("org.freedesktop.DBus.Error.ServiceUnknown")) => Ok(None),
        Err(error) => Err(error).context("cannot ask GNOME Shell for its state"),
    }
}

fn layout(bus: &Connection) -> Result<Layout> {
    let proxy = bus.with_proxy(DISPLAY_CONFIG, DISPLAY_CONFIG_PATH, CALL);
    let (serial, monitors, logical, _): (u32, Vec<Monitor>, Vec<LogicalMonitor>, PropMap) =
        proxy.method_call(DISPLAY_CONFIG, "GetCurrentState", ()).context("DisplayConfig.GetCurrentState failed")?;
    let [((connector, ..), modes, _)] = monitors.as_slice() else {
        bail!("expected one monitor from DisplayConfig, got {}", monitors.len());
    };
    let (mode, width, height, ..) = modes
        .iter()
        .find(|mode| prop_cast::<bool>(&mode.6, "is-current").copied() == Some(true))
        .with_context(|| format!("{connector} has no current mode"))?;
    let [(_, _, scale, ..)] = logical.as_slice() else {
        bail!("expected one logical monitor from DisplayConfig, got {}", logical.len());
    };
    Ok(Layout {
        serial,
        connector: connector.clone(),
        mode: mode.clone(),
        physical: (u32::try_from(*width)?, u32::try_from(*height)?),
        scale: *scale,
    })
}

fn apply_scale(bus: &Connection, layout: &Layout) -> Result<()> {
    let monitors = vec![(layout.connector.clone(), layout.mode.clone(), PropMap::new())];
    let logical = vec![(0i32, 0i32, SCALE, 0u32, true, monitors)];
    bus.with_proxy(DISPLAY_CONFIG, DISPLAY_CONFIG_PATH, CALL)
        .method_call::<(), _, _, _>(
            DISPLAY_CONFIG,
            "ApplyMonitorsConfig",
            (layout.serial, TEMPORARY, logical, PropMap::new()),
        )
        .context("DisplayConfig.ApplyMonitorsConfig failed")
}

fn probe_overlay(supervisor: &mut Supervisor, context: &Context) -> Result<OverlayProbe> {
    let exe = std::env::current_exe().context("cannot locate opendyv-lab-smoke for the overlay probe")?;
    let output = supervisor.run_named("probe-overlay", exe, ["probe-overlay"], deadline(context.timeout)?)?;
    serde_json::from_slice(&output.stdout).context("cannot parse the overlay probe")
}

fn probe_randr(supervisor: &mut Supervisor, context: &Context) -> Result<DisplayProbe> {
    let wayland = supervisor.remove_env("WAYLAND_DISPLAY");
    supervisor.set_env("XDG_SESSION_TYPE", "x11");
    let probe = probe_displays(supervisor, deadline(context.timeout)?);
    supervisor.set_env("XDG_SESSION_TYPE", "wayland");
    if let Some(wayland) = wayland {
        supervisor.set_env("WAYLAND_DISPLAY", wayland);
    }
    probe
}

fn start_target(supervisor: &mut Supervisor, context: &Context, bus: &Connection) -> Result<i32> {
    let script = supervisor.dir().join("gnome-target.js");
    fs::write(&script, TARGET_SCRIPT)?;
    let log = supervisor.dir().join("gnome-target.jsonl");
    let fill = format!("{:02x}{:02x}{:02x}", FILL.r, FILL.g, FILL.b);
    let pid = supervisor.start_with(
        "gnome-target",
        "gjs",
        [OsStr::new("-m"), script.as_os_str(), log.as_os_str(), OsStr::new(&fill)],
        &[("GDK_BACKEND", "wayland"), ("GSK_RENDERER", "cairo")],
        None,
    )?;
    let size = supervisor.wait_for(context.timeout, "the target to fill the monitor", |_, _| {
        let text = match fs::read_to_string(&log) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let sizes = text
            .split_inclusive('\n')
            .filter_map(|line| line.strip_suffix('\n'))
            .filter(|line| line.starts_with(r#"{"event":"size""#))
            .map(serde_json::from_str::<TargetSize>)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(sizes
            .into_iter()
            .find(|size| size.fullscreen && (size.width, size.height) == LOGICAL && (size.scale - SCALE).abs() < 1e-6))
    })?;
    ensure!(size.wayland, "the target did not use GDK's Wayland backend");
    ensure!(size.pointer, "the target's seat has no pointer, so the virtual pointer did not reach it");
    let window = supervisor.wait_for(context.timeout, "the target to be focused and fullscreen", |_, _| {
        Ok(describe(bus)?.and_then(|shell| shell.focus).filter(|w| w.pid == pid && w.fullscreen))
    })?;
    ensure!(
        window.client == "wayland" && (window.x, window.y, window.width, window.height) == (0, 0, LOGICAL.0, LOGICAL.1),
        "unexpected target window: {window:?}"
    );
    (context.say)(&format!(
        "target: {} ({}) native {} client, focused and fullscreen at 0,0 {}x{}, GTK surface scale {}, seat pointer {}",
        window.title.as_deref().unwrap_or("untitled"),
        window.app_id.as_deref().unwrap_or("no app id"),
        window.client,
        window.width,
        window.height,
        size.scale,
        size.pointer
    ));
    Ok(pid)
}

fn baseline(supervisor: &mut Supervisor, context: &Context, bus: &Connection, path: &Path) -> Result<Frame> {
    let until = deadline(context.timeout)?;
    let mut last = String::from("no capture yet");
    loop {
        supervisor.check_daemons()?;
        if Instant::now() >= until {
            bail!("the baseline capture does not show the target: {last} (saved at {})", path.display());
        }
        match screenshot(bus, path) {
            Ok(frame) if (frame.width, frame.height) != PHYSICAL => {
                bail!(
                    "Shell.Screenshot returned {}x{}, expected {}x{}",
                    frame.width,
                    frame.height,
                    PHYSICAL.0,
                    PHYSICAL.1
                )
            }
            Ok(frame) => {
                let (wrong, examples) = wrong_pixels(&frame, FILL);
                if wrong == 0 {
                    return Ok(frame);
                }
                last = format!("{wrong} pixels differ from the fill, first {examples:?}");
            }
            Err(error) => last = format!("{error:#}"),
        }
        pause(RETRY.min(until.saturating_duration_since(Instant::now())))?;
    }
}

fn screenshot(bus: &Connection, path: &Path) -> Result<Frame> {
    let file = path.to_str().context("the capture path is not UTF-8")?;
    let (done, written): (bool, String) = bus
        .with_proxy(SCREENSHOT, SCREENSHOT_PATH, CALL)
        .method_call(SCREENSHOT, "Screenshot", (false, false, file))
        .context("Shell.Screenshot failed")?;
    ensure!(done && written == file, "Shell.Screenshot did not write {file}");
    parse_png(&fs::read(path)?)
}

fn wrong_pixels(frame: &Frame, color: Rgb) -> (usize, Vec<(u32, u32, Rgb)>) {
    let mut wrong = (0..frame.height)
        .flat_map(|y| (0..frame.width).map(move |x| (x, y, frame.pixel(x, y))))
        .filter(|&(_, _, found)| found != color);
    let examples = wrong.by_ref().take(MISMATCH_EXAMPLES).collect::<Vec<_>>();
    (examples.len() + wrong.count(), examples)
}

fn xwayland_displays(tmp: &Path, shell_pid: i32) -> Result<BTreeSet<u32>> {
    let mut displays = BTreeSet::new();
    for entry in fs::read_dir(tmp)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(n) = name.to_str().and_then(|n| n.strip_prefix(".X")?.strip_suffix("-lock")?.parse().ok()) else {
            continue;
        };
        if fs::read_to_string(entry.path()).is_ok_and(|pid| pid.trim().parse() == Ok(shell_pid)) {
            displays.insert(n);
        }
    }
    Ok(displays)
}

fn remove_stale_xwayland(tmp: &Path, shell_pid: i32) {
    if Path::new(&format!("/proc/{shell_pid}")).exists() {
        return;
    }
    for n in xwayland_displays(tmp, shell_pid).unwrap_or_default() {
        let _ = fs::remove_file(tmp.join(format!(".X11-unix/X{n}")));
        let _ = fs::remove_file(tmp.join(format!(".X{n}-lock")));
    }
}

fn devices() -> Result<BTreeSet<PathBuf>> {
    let mut found = BTreeSet::new();
    let mut pending = children(std::process::id() as i32);
    while let Some(pid) = pending.pop() {
        if let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) {
            for entry in entries.flatten() {
                if let Ok(target) = fs::read_link(entry.path())
                    && target.starts_with("/dev/")
                    && !matches!(target.to_str(), Some("/dev/null" | "/dev/zero" | "/dev/urandom" | "/dev/random"))
                {
                    found.insert(target);
                }
            }
        }
        pending.extend(children(pid));
    }
    Ok(found)
}

fn children(pid: i32) -> Vec<i32> {
    let mut found = Vec::new();
    for task in fs::read_dir(format!("/proc/{pid}/task")).into_iter().flatten().flatten() {
        let children = fs::read_to_string(task.path().join("children")).unwrap_or_default();
        found.extend(children.split_whitespace().filter_map(|child| child.parse::<i32>().ok()));
    }
    found
}

fn touches_host(path: &Path) -> bool {
    let kms = path.starts_with("/dev/dri")
        && path.file_name().and_then(OsStr::to_str).is_some_and(|name| name.starts_with("card"));
    kms || path.starts_with("/dev/input") || path == Path::new("/dev/uinput")
}

struct Globals(Vec<String>);

impl Dispatch<WlRegistry, ()> for Globals {
    fn event(
        state: &mut Self,
        _: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &WaylandConnection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { interface, .. } = event {
            state.0.push(interface);
        }
    }
}

fn wayland_globals() -> Result<Vec<String>> {
    let connection = WaylandConnection::connect_to_env().context("cannot connect to the Wayland display")?;
    let mut queue = connection.new_event_queue();
    connection.display().get_registry(&queue.handle(), ());
    let mut globals = Globals(Vec::new());
    queue.roundtrip(&mut globals).context("cannot list the Wayland globals")?;
    Ok(globals.0)
}

pub fn run_probe_overlay() -> ExitCode {
    let probe = wayland_globals().and_then(|globals| {
        let primary = list_displays_detailed()?.primary_display()?;
        let (backend, refusal) = match DesktopOverlay::start(&primary, Arc::new(OverlayState::new()), |_| {}) {
            Ok(overlay) => (Some(overlay.backend().to_owned()), None),
            Err(reason) => (None, Some(reason.to_owned())),
        };
        let mask_tools = probe_screen_mask_tools(Some(&primary));
        Ok(OverlayProbe { globals, backend, refusal, mask_tools })
    });
    match probe.and_then(|probe| Ok(serde_json::to_writer(io::stdout(), &probe)?)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("overlay probe failed: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_buses_listen_only_where_asked_and_activate_nothing() {
        let config = bus_config("system", Path::new("/tmp/odv-test/system-bus"));
        assert!(config.contains("<type>system</type>"));
        assert!(config.contains("<listen>unix:path=/tmp/odv-test/system-bus</listen>"));
        for absent in ["servicedir", "standard_session_servicedirs", "standard_system_servicedirs", "include"] {
            assert!(!config.contains(absent), "{absent} must not appear");
        }
    }

    #[test]
    fn input_and_kms_devices_count_as_host_devices_but_render_nodes_do_not() {
        for path in ["/dev/input/event3", "/dev/uinput", "/dev/dri/card0", "/dev/dri/card1"] {
            assert!(touches_host(Path::new(path)), "{path}");
        }
        for path in ["/dev/dri/renderD128", "/dev/nvidia0", "/dev/shm/wayland"] {
            assert!(!touches_host(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn only_the_locks_and_sockets_of_an_exited_shell_are_removed() {
        let tmp = crate::TestDir::new();
        fs::create_dir(tmp.join(".X11-unix")).unwrap();
        let alive = std::process::id() as i32;
        let gone = i32::MAX;
        for (n, pid) in [(7, gone), (8, alive), (9, gone)] {
            fs::write(tmp.join(format!(".X{n}-lock")), format!("{pid:>10}\n")).unwrap();
            fs::write(tmp.join(format!(".X11-unix/X{n}")), "").unwrap();
        }
        assert_eq!(xwayland_displays(&tmp, gone).unwrap(), BTreeSet::from([7, 9]));
        remove_stale_xwayland(&tmp, alive);
        assert_eq!(xwayland_displays(&tmp, alive).unwrap(), BTreeSet::from([8]));
        remove_stale_xwayland(&tmp, gone);
        assert!(xwayland_displays(&tmp, gone).unwrap().is_empty());
        for n in [7, 9] {
            assert!(!tmp.join(format!(".X11-unix/X{n}")).exists());
        }
        assert!(tmp.join(".X8-lock").exists() && tmp.join(".X11-unix/X8").exists());
    }

    #[test]
    fn every_pixel_off_the_fill_is_reported() {
        let mut pixels = vec![FILL; 12];
        pixels[5] = Rgb::BLACK;
        let frame = Frame::new(4, 3, pixels).unwrap();
        assert_eq!(wrong_pixels(&frame, FILL), (1, vec![(1, 1, Rgb::BLACK)]));
        let dark = Frame::new(4, 3, vec![Rgb::BLACK; 12]).unwrap();
        assert_eq!(wrong_pixels(&dark, FILL).0, 12);
        assert_eq!(wrong_pixels(&dark, FILL).1.len(), MISMATCH_EXAMPLES);
    }
}
