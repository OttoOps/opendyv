use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use opendyv_platform::{DisplayCoordinateSpace, DisplayServer};

use crate::capture::parse_xwd;
use crate::expect::{Injector, LogTail};
use crate::supervisor::{Supervisor, check_interrupt, deadline};
use crate::{Context, DisplayProbe, HEIGHT, WIDTH, check_capture, expect, probe_displays};

pub const TOOLS: &[&str] = &["Xvfb", "openbox", "xprop", "xdpyinfo", "xwininfo", "xwd", "xdotool"];

pub fn run(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
    let display = start_xvfb(supervisor, context)?;
    supervisor.set_env("DISPLAY", &display);
    supervisor.set_env("XDG_SESSION_TYPE", "x11");
    let xtest = supervisor.run("xdpyinfo", ["-ext", "XTEST"], deadline(context.timeout)?)?.stdout_text();
    if !xtest.lines().any(|line| line.starts_with("XTEST version")) {
        bail!("the X server has no XTEST extension, so input cannot be injected");
    }
    (context.say)(&format!("session: Xvfb on {display} at {WIDTH}x{HEIGHT}x24 with XTEST"));

    let probe = probe_displays(supervisor, deadline(context.timeout)?)?;
    supervisor.check_daemons()?;
    verify_x11_display_probe(&probe)?;
    (context.say)(&format!(
        "display discovery (x11): {} {}x{} @ {},{} scale={} primary={}",
        probe.primary.name,
        probe.primary.width,
        probe.primary.height,
        probe.primary.x,
        probe.primary.y,
        probe.primary.scale_factor,
        probe.primary.is_primary,
    ));

    supervisor.start("openbox", "openbox", ["--sm-disable"])?;
    supervisor.wait_for(context.timeout, "openbox to manage the screen", |supervisor, until| {
        let output = supervisor.try_run("xprop", ["-root", "_NET_SUPPORTING_WM_CHECK"], until)?;
        let Some(support_window) =
            output.success().then(|| parse_supporting_wm_window(&output.stdout_text())).flatten()
        else {
            return Ok(None);
        };
        let focus = supervisor.try_run("xdotool", ["getwindowfocus"], until)?;
        let focused = focus.success().then(|| focus.stdout_text().trim().parse::<u64>().ok()).flatten();
        Ok((focused == Some(support_window)).then_some(()))
    })?;
    (context.say)("session: openbox manages the screen");

    let log_path = supervisor.dir().join("lab-x11.jsonl");
    let mut log = LogTail::new(&log_path);
    supervisor.start(
        "opendyv-lab",
        context.lab_bin,
        [OsStr::new("--backend"), OsStr::new("x11"), OsStr::new("--log"), log_path.as_os_str()],
    )?;
    let presented = expect::presented(supervisor, &mut log, context.timeout, (WIDTH, HEIGHT))?;
    (context.say)(&format!("opendyv-lab presented {WIDTH}x{HEIGHT} at scale 1 after {} ms", presented.t_us / 1000));

    let window =
        supervisor.wait_for(context.timeout, "the lab window to be focused and fullscreen", |supervisor, until| {
            let focus = supervisor.try_run("xdotool", ["getwindowfocus"], until)?;
            let Ok(id) = focus.stdout_text().trim().parse::<u64>() else { return Ok(None) };
            let info = supervisor.try_run("xwininfo", ["-id", &id.to_string()], until)?.stdout_text();
            let state = supervisor.try_run("xprop", ["-id", &id.to_string(), "_NET_WM_STATE"], until)?;
            Ok((state.success() && fullscreen_lab_window(&info, &state.stdout_text())).then_some(id))
        })?;
    (context.say)(&format!("window {window:#x} \"opendyv-lab\" is focused at 0,0 {WIDTH}x{HEIGHT}"));

    let capture = supervisor.dir().join("capture-x11.xwd");
    let comparison = check_capture(supervisor, context, &capture, |supervisor, until| {
        supervisor.run(
            "xwd",
            [OsStr::new("-root"), OsStr::new("-silent"), OsStr::new("-out"), capture.as_os_str()],
            until,
        )?;
        parse_xwd(&std::fs::read(&capture)?)
    })?;
    (context.say)(&format!("capture (xwd -root): {comparison}"));

    expect::input_round(supervisor, &mut log, &mut Xdotool(context.timeout), context.timeout, context.say)?;

    verify_x11_hidpi_discovery(supervisor, context)
}

fn verify_x11_hidpi_discovery(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
    supervisor.run(
        "xprop",
        ["-root", "-f", "RESOURCE_MANAGER", "8s", "-set", "RESOURCE_MANAGER", "Xft.dpi:\t192\n"],
        deadline(context.timeout)?,
    )?;
    let probe = probe_displays(supervisor, deadline(context.timeout)?)?;
    supervisor.check_daemons()?;
    if probe.display_server != DisplayServer::X11 {
        bail!("expected DisplayServer::X11 in HiDPI probe, got {:?}", probe.display_server);
    }
    if !probe.geometry_authoritative {
        bail!("expected authoritative X11 HiDPI layout, got {probe:?}");
    }
    let primary = &probe.primary;
    let space = probe.coordinate_space;
    if space != DisplayCoordinateSpace::Physical {
        bail!("expected DisplayCoordinateSpace::Physical in X11 HiDPI probe, got {space:?}");
    }
    // X11 root-window coordinates stay in physical pixels (matching XTest/XShm) even at 2x Xft.dpi.
    if primary.width != WIDTH
        || primary.height != HEIGHT
        || primary.x != 0
        || primary.y != 0
        || (primary.scale_factor - 2.0).abs() > 1e-4
        || primary.physical_size_in(space) != (WIDTH, HEIGHT)
        || primary.logical_size_in(space) != (WIDTH / 2, HEIGHT / 2)
        || primary.resolve_point(0.5, 0.5, Some(true)) != (WIDTH as i32 / 2, HEIGHT as i32 / 2)
        || primary.resolve_point(f64::from(WIDTH) / 2.0, f64::from(HEIGHT) / 2.0, Some(false))
            != (WIDTH as i32 / 2, HEIGHT as i32 / 2)
        || primary.resolve_logical_point_in(f64::from(WIDTH) / 4.0, f64::from(HEIGHT) / 4.0, space)
            != (WIDTH as i32 / 2, HEIGHT as i32 / 2)
    {
        bail!("unexpected X11 HiDPI display probe: {primary:?}");
    }
    let (logical_w, logical_h) = primary.logical_size_in(space);
    (context.say)(&format!(
        "display discovery (x11 HiDPI): {} {}x{} @ {},{} scale={} logical={}x{}",
        primary.name, primary.width, primary.height, primary.x, primary.y, primary.scale_factor, logical_w, logical_h,
    ));

    // Verify Wayland -> X11 fallback against the live Xvfb server reports Physical coordinate
    // space and marks layout non-authoritative for live Wayland input.
    supervisor.set_env("XDG_SESSION_TYPE", "wayland");
    supervisor.set_env("WAYLAND_DISPLAY", "nonexistent-wayland-socket");
    let fallback = probe_displays(supervisor, deadline(context.timeout)?)?;
    supervisor.check_daemons()?;
    if fallback.display_server != DisplayServer::Wayland
        || fallback.coordinate_space != DisplayCoordinateSpace::Physical
        || fallback.geometry_authoritative
        || fallback.primary.width != WIDTH
        || fallback.primary.height != HEIGHT
    {
        bail!("unexpected Wayland -> X11 fallback probe: {fallback:?}");
    }
    (context.say)("display discovery (wayland->x11 fallback): physical 1280x720 non-authoritative");
    Ok(())
}

fn verify_x11_display_probe(probe: &DisplayProbe) -> Result<()> {
    if probe.display_server != DisplayServer::X11 {
        bail!("expected DisplayServer::X11, got {:?}", probe.display_server);
    }
    if !probe.geometry_authoritative {
        bail!("expected authoritative X11 RandR layout, got {probe:?}");
    }
    if probe.displays.len() != 1 {
        bail!("expected 1 X11 display, got {}: {:?}", probe.displays.len(), probe.displays);
    }
    let primary = &probe.primary;
    if primary.width != WIDTH
        || primary.height != HEIGHT
        || primary.x != 0
        || primary.y != 0
        || (primary.scale_factor - 1.0).abs() > 1e-4
        || !primary.is_primary
    {
        bail!("unexpected X11 primary display: {primary:?}");
    }
    if primary.resolve_point(0.5, 0.5, Some(true)) != (WIDTH as i32 / 2, HEIGHT as i32 / 2)
        || primary.resolve_point(1.0, 1.0, Some(true)) != (WIDTH as i32 - 1, HEIGHT as i32 - 1)
    {
        bail!("unexpected X11 coordinate resolution on {primary:?}");
    }
    Ok(())
}

fn start_xvfb(supervisor: &mut Supervisor, context: &Context) -> Result<String> {
    let authority =
        std::path::Path::new(supervisor.env("XDG_RUNTIME_DIR").context("no XDG_RUNTIME_DIR")?).join("Xauthority");
    let mut cookie = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut cookie)?;
    let mut auth = File::options().create_new(true).write(true).mode(0o600).open(&authority)?;
    // FamilyWild with empty address and display fields lets Xvfb allocate the number via -displayfd.
    auth.write_all(&u16::MAX.to_be_bytes())?;
    for field in [b"".as_slice(), b"", b"MIT-MAGIC-COOKIE-1", &cookie] {
        auth.write_all(&(field.len() as u16).to_be_bytes())?;
        auth.write_all(field)?;
    }
    drop(auth);
    supervisor.set_env("XAUTHORITY", &authority);
    let mut fds = [0; 2];
    // SAFETY: pipe2 writes two new descriptors into the array, which are owned below.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(io::Error::last_os_error()).context("cannot create the -displayfd pipe");
    }
    // SAFETY: both descriptors were just created by pipe2 and nothing else owns them.
    let (read_end, write_end) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    let screen = format!("{WIDTH}x{HEIGHT}x24");
    supervisor.start_with(
        "Xvfb",
        "Xvfb",
        ["-displayfd", "3", "-screen", "0", &screen, "-nolisten", "tcp", "-noreset", "-dpi", "96", "-auth"]
            .map(OsStr::new)
            .into_iter()
            .chain([authority.as_os_str()]),
        &[],
        Some(write_end.as_raw_fd()),
    )?;
    drop(write_end);
    let mut reader = File::from(read_end);
    let mut text = String::new();
    supervisor.wait_for(context.timeout, "Xvfb to report its display", |_, _| {
        check_interrupt()?;
        let mut chunk = [0; 16];
        match reader.read(&mut chunk) {
            Ok(0) => bail!("Xvfb closed -displayfd without a display number"),
            Ok(read) => text.push_str(&String::from_utf8_lossy(&chunk[..read])),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error).context("cannot read the display number"),
        }
        Ok(text.ends_with('\n').then(|| format!(":{}", text.trim())))
    })
}

fn parse_supporting_wm_window(xprop: &str) -> Option<u64> {
    let (_, tail) = xprop.split_once("window id #")?;
    let hex = tail.trim().split([',', ' ', '\n', '\r']).next()?.strip_prefix("0x")?;
    u64::from_str_radix(hex, 16).ok().filter(|&id| id != 0)
}

fn fullscreen_lab_window(xwininfo: &str, state: &str) -> bool {
    let field = |name: &str| {
        xwininfo
            .lines()
            .find_map(|line| line.trim().strip_prefix(name))
            .and_then(|value| value.trim().parse::<i64>().ok())
    };
    state.split([',', ' ', '\n']).any(|atom| atom == "_NET_WM_STATE_FULLSCREEN")
        && xwininfo.contains("\"opendyv-lab\"")
        && field("Absolute upper-left X:") == Some(0)
        && field("Absolute upper-left Y:") == Some(0)
        && field("Width:") == Some(i64::from(WIDTH))
        && field("Height:") == Some(i64::from(HEIGHT))
}

struct Xdotool(Duration);

impl Xdotool {
    fn send(&self, supervisor: &mut Supervisor, args: &[&str]) -> Result<()> {
        supervisor.run("xdotool", args, deadline(self.0)?).map(drop)
    }
}

impl Injector for Xdotool {
    fn name(&self) -> &'static str {
        "XTEST via xdotool"
    }

    fn pointer_to(&mut self, supervisor: &mut Supervisor, x: f64, y: f64) -> Result<()> {
        self.send(supervisor, &["mousemove", &(x as i32).to_string(), &(y as i32).to_string()])
    }

    fn click_left(&mut self, supervisor: &mut Supervisor) -> Result<()> {
        self.send(supervisor, &["click", "1"])
    }

    fn wheel_up(&mut self, supervisor: &mut Supervisor) -> Result<()> {
        self.send(supervisor, &["click", "4"])
    }

    fn tap_a(&mut self, supervisor: &mut Supervisor) -> Result<()> {
        self.send(supervisor, &["key", "a"])
    }

    fn shift_tap_a(&mut self, supervisor: &mut Supervisor) -> Result<()> {
        self.send(supervisor, &["key", "shift+a"])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INFO: &str = "
xwininfo: Window id: 0x400002 \"opendyv-lab\"

  Absolute upper-left X:  0
  Absolute upper-left Y:  0
  Relative upper-left X:  0
  Relative upper-left Y:  0
  Width: 1280
  Height: 720
";

    #[test]
    fn only_the_lab_window_covering_the_screen_counts() {
        let state = "_NET_WM_STATE(ATOM) = _NET_WM_STATE_FULLSCREEN, _NET_WM_STATE_FOCUSED";
        assert!(!fullscreen_lab_window(INFO, "_NET_WM_STATE(ATOM) = _NET_WM_STATE_MAXIMIZED_VERT"));
        assert!(fullscreen_lab_window(INFO, state));
        assert!(!fullscreen_lab_window(&INFO.replace("X:  0", "X:  1"), state));
        assert!(!fullscreen_lab_window(&INFO.replace("Height: 720", "Height: 700"), state));
        assert!(!fullscreen_lab_window(&INFO.replace("opendyv-lab", "Openbox"), state));
    }

    #[test]
    fn supporting_wm_window_parser_extracts_nonzero_hex_id() {
        assert_eq!(
            parse_supporting_wm_window("_NET_SUPPORTING_WM_CHECK(WINDOW): window id # 0x20011f\n"),
            Some(0x20011f)
        );
        assert_eq!(
            parse_supporting_wm_window("_NET_SUPPORTING_WM_CHECK(WINDOW): window id # 0x40000E, 0x0"),
            Some(0x40000e)
        );
        assert_eq!(parse_supporting_wm_window("_NET_SUPPORTING_WM_CHECK(WINDOW): window id # 0x0\n"), None);
        assert_eq!(parse_supporting_wm_window("_NET_SUPPORTING_WM_CHECK:  not found.\n"), None);
        assert_eq!(parse_supporting_wm_window("_NET_SUPPORTING_WM_CHECK:  no such atom on any window.\n"), None);
    }
}
