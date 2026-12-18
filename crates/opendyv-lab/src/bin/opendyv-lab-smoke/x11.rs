use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use opendyv_platform::{DisplayCoordinateSpace, DisplayServer, InputBackendKind};

use crate::capture::{Frame, parse_xwd};
use crate::expect::{Injector, LogTail};
use crate::input_verify;
use crate::supervisor::{Supervisor, check_interrupt, deadline};
use crate::{
    CaptureProbe, Context, DisplayProbe, HEIGHT, WIDTH, check_capture, expect, probe_capture, probe_capture_error,
    probe_capture_without_shm, probe_displays,
};

pub const TOOLS: &[&str] =
    &["Xvfb", "openbox", "xcompmgr", "dbus-daemon", "xprop", "xdpyinfo", "xwininfo", "xwd", "xdotool", "wmctrl"];

pub fn start(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
    start_server(supervisor, context)?;
    start_openbox(supervisor, context)
}

fn start_server(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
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
    Ok(())
}

fn start_openbox(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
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

    supervisor.start("xcompmgr", "xcompmgr", std::iter::empty::<&str>())?;
    supervisor.wait_for(context.timeout, "xcompmgr to composite the screen", |supervisor, until| {
        let output = supervisor.try_run("xdotool", ["search", "--name", "^xcompmgr$"], until)?;
        Ok(output.success().then_some(()))
    })?;
    (context.say)("session: xcompmgr composites the screen");

    Ok(())
}

pub fn run(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
    start_server(supervisor, context)?;
    crate::windows::verify(supervisor, context, false)?;
    (context.say)(
        "window tracking (x11 bare): stacking, bounds and override-redirect popups read, focus reported unknown",
    );
    start_openbox(supervisor, context)?;
    crate::windows::verify(supervisor, context, true)?;
    crate::picker::verify_x11(supervisor, context)?;
    crate::gui::verify(supervisor, context, capture_screen, close_gui)?;
    crate::e2e::interrupt::verify(supervisor, context, DisplayServer::X11, |_, _| Ok(()))?;
    crate::e2e::privacy::verify_denied_window(
        supervisor,
        context,
        DisplayServer::X11,
        None,
        capture_screen,
        |_| Ok(()),
        |_, _| Ok(()),
    )?;
    crate::e2e::privacy_live::verify_live_privacy_suite(
        supervisor,
        context,
        DisplayServer::X11,
        None,
        capture_screen,
        |_| Ok(()),
        |_, _| Ok(()),
    )?;
    crate::e2e::privacy_controls::verify_privacy_controls_suite(
        supervisor,
        context,
        DisplayServer::X11,
        None,
        capture_screen,
        close_gui,
        |_| Ok(()),
        |_, _| Ok(()),
    )?;

    let log_path = supervisor.dir().join("lab-x11.jsonl");
    let barrier_sock = supervisor.dir().join("lab-x11-barrier.sock");
    let mut log = LogTail::new(&log_path);
    supervisor.start(
        "opendyv-lab",
        context.lab_bin,
        [
            OsStr::new("--backend"),
            OsStr::new("x11"),
            OsStr::new("--log"),
            log_path.as_os_str(),
            OsStr::new("--barrier-sock"),
            barrier_sock.as_os_str(),
        ],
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
    let comparison =
        check_capture(supervisor, context, &capture, |supervisor, until| capture_screen(supervisor, until, &capture))?;
    (context.say)(&format!("capture (xwd -root): {comparison}"));

    verify_x11_h264_capture(supervisor, context)?;
    crate::screen_tools::verify(supervisor, context, &mut Xdotool(context.timeout), capture_screen)?;

    expect::input_round(supervisor, &mut log, &mut Xdotool(context.timeout), context.timeout, context.say)?;

    let mut x11_barrier = |sup: &mut Supervisor, marker_id: u64| -> Result<()> {
        Xdotool(context.timeout).sync(sup)?;
        input_verify::send_lab_marker(&barrier_sock, marker_id)
    };
    input_verify::verify_dry_run_isolation(supervisor, &mut log, context, "x11", &[], &mut x11_barrier)?;
    crate::e2e::doctor(supervisor, context, DisplayServer::X11)?;
    crate::e2e::verify(supervisor, context, &mut log, &mut x11_barrier)?;
    crate::e2e::verify_live(supervisor, context, &mut log, &mut x11_barrier, capture_screen, |_, _| Ok(()))?;
    crate::e2e::mcp::verify(supervisor, context, DisplayServer::X11, &mut log, &mut x11_barrier, |_, _| Ok(()))?;
    input_verify::verify_full_input_suite(
        supervisor,
        &mut log,
        DisplayServer::X11,
        InputBackendKind::Enigo,
        context.timeout,
        context.say,
        &mut x11_barrier,
    )?;
    input_verify::verify_teardown_release(
        supervisor,
        &mut log,
        InputBackendKind::Enigo,
        context.timeout,
        context.say,
        &mut x11_barrier,
    )?;

    verify_x11_hidpi_discovery(supervisor, context)
}

fn capture_screen(supervisor: &mut Supervisor, until: Instant, path: &std::path::Path) -> Result<Frame> {
    supervisor.run("xwd", [OsStr::new("-root"), OsStr::new("-silent"), OsStr::new("-out"), path.as_os_str()], until)?;
    parse_xwd(&std::fs::read(path)?)
}

fn close_gui(supervisor: &mut Supervisor, pid: i32, until: Instant) -> Result<()> {
    let window = supervisor.run(
        "xdotool",
        ["search", "--onlyvisible", "--all", "--pid", &pid.to_string(), "--name", "^opendyv - Skydive Launcher$"],
        until,
    )?;
    let id = window.stdout_text().trim().parse::<u64>().context("expected one visible opendyv GUI window")?;
    supervisor.run("wmctrl", ["-ic", &format!("{id:#x}")], until)?;
    Ok(())
}

fn verify_x11_h264_capture(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
    // Capture 5 frames at 2 fps (keyframe_interval = 4 -> exact IDR frames at indices 0 and 4)
    // over MIT-SHM at native 1280x720, plus GetImage fallback and bilinear-downscaled 640x360.
    let full = probe_capture(supervisor, WIDTH, 2, 5, deadline(context.timeout)?)?;
    supervisor.check_daemons()?;
    validate_x11_capture_probe(&full, "x11-shm", (WIDTH, HEIGHT), 5, &[0, 4])?;
    (context.say)(&format!(
        "capture (H264ScreenCapturer {} {}x{}): {} frames ({} IDR independently decoded, SPS profile={} flags={:#04x} level={}), {}",
        full.backend,
        full.decoded_width,
        full.decoded_height,
        full.frames_decoded,
        full.independent_keyframe_decodes,
        full.sps_profile_idc,
        full.sps_constraint_flags,
        full.sps_level_idc,
        full.comparison_summary,
    ));

    let getimage = probe_capture_without_shm(supervisor, WIDTH, 2, 5, deadline(context.timeout)?)?;
    supervisor.check_daemons()?;
    validate_x11_capture_probe(&getimage, "x11-getimage", (WIDTH, HEIGHT), 5, &[0, 4])?;
    (context.say)(&format!(
        "capture (H264ScreenCapturer {} {}x{}): {} frames ({} IDR independently decoded, SPS profile={} flags={:#04x} level={}), {}",
        getimage.backend,
        getimage.decoded_width,
        getimage.decoded_height,
        getimage.frames_decoded,
        getimage.independent_keyframe_decodes,
        getimage.sps_profile_idc,
        getimage.sps_constraint_flags,
        getimage.sps_level_idc,
        getimage.comparison_summary,
    ));

    let scaled = probe_capture(supervisor, WIDTH / 2, 4, 2, deadline(context.timeout)?)?;
    supervisor.check_daemons()?;
    validate_x11_capture_probe(&scaled, "x11-shm", (WIDTH / 2, HEIGHT / 2), 2, &[0])?;
    (context.say)(&format!(
        "capture (H264ScreenCapturer {} downscaled {}x{}): {} frames (SPS profile={} flags={:#04x} level={}), {}",
        scaled.backend,
        scaled.decoded_width,
        scaled.decoded_height,
        scaled.frames_decoded,
        scaled.sps_profile_idc,
        scaled.sps_constraint_flags,
        scaled.sps_level_idc,
        scaled.comparison_summary,
    ));
    Ok(())
}

fn validate_x11_capture_probe(
    probe: &CaptureProbe,
    expected_backend: &str,
    expected_dims: (u32, u32),
    expected_frames: usize,
    expected_keyframes: &[usize],
) -> Result<()> {
    if probe.backend != expected_backend {
        bail!("expected capture backend {expected_backend:?}, got {:?}", probe.backend);
    }
    if (probe.encoded_width, probe.encoded_height) != expected_dims {
        bail!(
            "unexpected H.264 encoded dimensions {}x{}, expected {}x{}",
            probe.encoded_width,
            probe.encoded_height,
            expected_dims.0,
            expected_dims.1
        );
    }
    if (probe.decoded_width, probe.decoded_height) != expected_dims {
        bail!(
            "unexpected H.264 decoded dimensions {}x{}, expected {}x{}",
            probe.decoded_width,
            probe.decoded_height,
            expected_dims.0,
            expected_dims.1
        );
    }
    if probe.frames_captured != expected_frames
        || probe.frames_decoded != expected_frames
        || probe.frames_compared != expected_frames
    {
        bail!(
            "expected {expected_frames} captured, decoded & compared frames, got captured={} decoded={} compared={}",
            probe.frames_captured,
            probe.frames_decoded,
            probe.frames_compared
        );
    }
    if probe.keyframe_indices != expected_keyframes {
        bail!("expected exact IDR keyframes {:?}, got {:?}", expected_keyframes, probe.keyframe_indices);
    }
    if probe.independent_keyframe_decodes != expected_keyframes.len() {
        bail!(
            "expected {} independent IDR keyframe decodes, got {}",
            expected_keyframes.len(),
            probe.independent_keyframe_decodes
        );
    }
    if probe.sps_profile_idc != 66 || (probe.sps_constraint_flags & 0x40) == 0 || probe.sps_level_idc > 31 {
        bail!(
            "H.264 SPS incompatible with SDP profile-level-id=42e01f: profile_idc={} constraint_flags={:#04x} level_idc={}",
            probe.sps_profile_idc,
            probe.sps_constraint_flags,
            probe.sps_level_idc
        );
    }
    if probe.cells_checked != opendyv_lab::fiducial::COLUMNS * opendyv_lab::fiducial::ROWS
        || probe.cells_mismatched != 0
    {
        bail!("decoded H.264 fiducial mismatch: {}", probe.comparison_summary);
    }
    Ok(())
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

    // Verify X11 H.264 capture at 2x Xft.dpi still captures full physical 1280x720 pixels and
    // matches every fiducial cell.
    let hidpi_capture = probe_capture(supervisor, WIDTH, 4, 2, deadline(context.timeout)?)?;
    supervisor.check_daemons()?;
    validate_x11_capture_probe(&hidpi_capture, "x11-shm", (WIDTH, HEIGHT), 2, &[0])?;
    if (hidpi_capture.display.scale_factor - 2.0).abs() > 1e-4 {
        bail!("expected scale_factor=2.0 on X11 HiDPI capture, got {:?}", hidpi_capture.display);
    }
    (context.say)(&format!(
        "capture (H264ScreenCapturer {} HiDPI scale=2): {}x{}, {}",
        hidpi_capture.backend,
        hidpi_capture.decoded_width,
        hidpi_capture.decoded_height,
        hidpi_capture.comparison_summary,
    ));

    // Verify Wayland -> X11 fallback against the live Xvfb server reports Physical coordinate
    // space and marks layout non-authoritative for live Wayland input, while screen capture
    // refuses rootless XWayland capture instead of silently streaming an unverified X server.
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
    let xwayland_capture_err = probe_capture_error(supervisor, deadline(context.timeout)?)?;
    supervisor.check_daemons()?;
    if !xwayland_capture_err.to_lowercase().contains("wayland") || !xwayland_capture_err.contains("$DISPLAY") {
        bail!("unexpected Wayland+DISPLAY capture error message: {xwayland_capture_err}");
    }
    (context.say)(
        "display discovery (wayland->x11 fallback): physical 1280x720 non-authoritative; capture refused XWayland",
    );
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

    fn sync(&self, supervisor: &mut Supervisor) -> Result<()> {
        self.send(supervisor, &["getmouselocation"])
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

    fn left_button(&mut self, supervisor: &mut Supervisor, pressed: bool) -> Result<()> {
        self.send(supervisor, &[if pressed { "mousedown" } else { "mouseup" }, "1"])
    }

    fn escape(&mut self, supervisor: &mut Supervisor) -> Result<()> {
        self.send(supervisor, &["key", "Escape"])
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
