use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use opendyv_platform::{DisplayCoordinateSpace, DisplayServer, InputBackendKind};
use reis::PendingRequestResult;
use reis::eis;
use reis::enumflags2::BitFlags;
use reis::handshake::EisHandshaker;
use reis::request::{DeviceCapability, EisRequest, EisRequestConverter};
use serde_json::Value;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_pointer::{Axis, AxisSource, ButtonState};
use wayland_client::protocol::{wl_registry, wl_seat::WlSeat};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;
use xkbcommon::xkb;

use crate::capture::{Frame, parse_ppm};
use crate::expect::{Injector, LogTail};
use crate::input_verify;
use crate::supervisor::{Supervisor, deadline};
use crate::{
    CaptureProbe, Context, DisplayProbe, HEIGHT, WIDTH, check_capture, expect, probe_capture_paced, probe_displays,
};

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
const XKB_V1: u32 = 1;
const WHEEL_STEP: f64 = 15.0;

pub const TOOLS: &[&str] =
    &["sway", "swaymsg", "grim", "dbus-daemon", "dbus-send", "pipewire", "pw-dump", "wireplumber"];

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

    let _portal_relay = start_portal_stack(supervisor, context, &runtime, &config_home, &display)?;

    crate::gui::verify(supervisor, context, capture_screen, close_gui)?;

    let log_path = supervisor.dir().join("lab-wayland.jsonl");
    let barrier_sock = supervisor.dir().join("lab-wayland-barrier.sock");
    let mut log = LogTail::new(&log_path);
    supervisor.start(
        "opendyv-lab",
        context.lab_bin,
        [
            OsStr::new("--backend"),
            OsStr::new("wayland"),
            OsStr::new("--redraw-ms"),
            OsStr::new("50"),
            OsStr::new("--log"),
            log_path.as_os_str(),
            OsStr::new("--barrier-sock"),
            barrier_sock.as_os_str(),
        ],
    )?;
    let presented = expect::presented(supervisor, &mut log, context.timeout, (WIDTH, HEIGHT))?;
    (context.say)(&format!("opendyv-lab presented {WIDTH}x{HEIGHT} at scale 1 after {} ms", presented.t_us / 1000));

    supervisor.wait_for(context.timeout, "the lab window to be focused and fullscreen", |supervisor, until| {
        let tree = supervisor.try_run("swaymsg", ["--raw", "--type", "get_tree"], until)?;
        Ok((tree.success() && focused_fullscreen_lab(&tree.stdout)).then_some(()))
    })?;
    (context.say)(&format!("window \"opendyv-lab\" is focused and fullscreen at 0,0 {WIDTH}x{HEIGHT}"));

    let capture = supervisor.dir().join("capture-wayland.ppm");
    let comparison =
        check_capture(supervisor, context, &capture, |supervisor, until| capture_screen(supervisor, until, &capture))?;
    (context.say)(&format!("capture (grim, wlr-screencopy): {comparison}"));

    verify_wayland_h264_capture(supervisor, context)?;

    expect::input_round(supervisor, &mut log, &mut input, context.timeout, context.say)?;

    // Verify Wayland Unavailable detection and error reporting before enabling in-lab EIS.
    let mut wl_barrier = |sup: &mut Supervisor, marker_id: u64| -> Result<()> {
        input.sync(sup)?;
        input_verify::send_lab_marker(&barrier_sock, marker_id)
    };
    input_verify::verify_wayland_unavailable(supervisor, &mut log, context.timeout, context.say, &mut wl_barrier)?;

    // Verify hardened ydotool 1.x fallback auto-detection, `--` argument safety, teardown, and dry-run.
    input_verify::verify_wayland_ydotool_fallback(supervisor, &mut log, context, &mut wl_barrier)?;

    // Start an in-lab EIS v3 server bridged to sway's wlroots virtual pointer/keyboard and expose
    // it via a relative `$LIBEI_SOCKET` inside `$XDG_RUNTIME_DIR` to test real `PortalEisDriver`.
    let eis_socket_name = "opendyv-lab-eis.sock";
    let eis_bridge = EisBridge::start(
        runtime.join(eis_socket_name),
        input.handle(),
        input.keymap_path().to_owned(),
        input.keymap_len(),
    )?;
    supervisor.set_env("LIBEI_SOCKET", eis_socket_name);

    crate::e2e::doctor(supervisor, context, DisplayServer::Wayland)?;
    let (doctor_conns, _) = eis_bridge.sync_snapshot(supervisor, context.timeout)?;
    ensure!(doctor_conns > 0, "doctor did not probe the lab EIS socket");

    let mut eis_barrier = |sup: &mut Supervisor, marker_id: u64| -> Result<()> {
        let _ = eis_bridge.sync_snapshot(sup, context.timeout)?;
        input.sync(sup)?;
        input_verify::send_lab_marker(&barrier_sock, marker_id)
    };

    // Under `--dry-run`, `opendyv` must emit 0 synthetic events AND never open `$LIBEI_SOCKET`.
    input_verify::verify_dry_run_isolation(supervisor, &mut log, context, "wayland EIS env", &[], &mut eis_barrier)?;
    crate::e2e::verify(supervisor, context, &mut log, &mut eis_barrier)?;
    let dry_run_conns = eis_bridge.sync_snapshot(supervisor, context.timeout)?.0 - doctor_conns;
    ensure!(dry_run_conns == 0, "Wayland --dry-run opened {dry_run_conns} EIS socket connection(s), expected 0");
    (context.say)("dry-run (wayland EIS env): verified 0 connections opened to $LIBEI_SOCKET");

    let baseline = supervisor.wait_for(context.timeout, "initial PipeWire video snapshot", video_nodes)?;
    let mut live_sessions = 0;
    let mut live_barrier = |sup: &mut Supervisor, marker_id: u64| {
        eis_bridge.drain_input(sup, context.timeout)?;
        wl_barrier(sup, marker_id)
    };
    crate::e2e::verify_live(supervisor, context, &mut log, &mut live_barrier, |sup, until| {
        let remaining = || until.saturating_duration_since(Instant::now());
        let (_, traces) = eis_bridge.sync_snapshot(sup, remaining())?;
        sup.wait_for(remaining(), "live PipeWire video nodes to disappear", |sup, end| {
            Ok(video_nodes(sup, end)?.filter(|nodes| nodes.is_subset(&baseline)))
        })?;
        live_sessions += 1;
        verify_eis_lifecycle_traces(&traces, live_sessions)
    })?;

    // Full Wayland EIS command suite and teardown/cancellation release verified against opendyv-lab.
    input_verify::verify_full_input_suite(
        supervisor,
        &mut log,
        DisplayServer::Wayland,
        InputBackendKind::LinuxWaylandPortal,
        context.timeout,
        context.say,
        &mut eis_barrier,
    )?;
    input_verify::verify_teardown_release(
        supervisor,
        &mut log,
        InputBackendKind::LinuxWaylandPortal,
        context.timeout,
        context.say,
        &mut eis_barrier,
    )?;
    // Expect 3 more EIS v3 sessions (full suite, teardown release_all/cancel/shutdown, and Drop),
    // each transitioning both virtual devices in strict order through Created -> Ready ->
    // StartEmulating -> StopEmulating -> Closed followed by a single Disconnect.
    let (_, traces) = eis_bridge.sync_snapshot(supervisor, context.timeout)?;
    verify_eis_lifecycle_traces(&traces, live_sessions + 3)?;
    (context.say)(&format!(
        "input (wayland EIS v3 lifecycle): {} active sessions verified (each pointer+keyboard: Created->Ready->StartEmulating->StopEmulating->Closed + 1 Disconnect)",
        traces.len()
    ));

    supervisor.remove_env("LIBEI_SOCKET");
    drop(eis_bridge);

    verify_multi_output_hidpi_discovery(supervisor, context)?;

    (context.gap)(
        "Wayland EIS is bridged in-lab via $LIBEI_SOCKET to wlroots virtual input and ydotool uses a scoped CLI stub over a real SOCK_DGRAM socket; kernel /dev/uinput delivery and interactive GNOME/KDE portal consent dialogs are not exercised",
    );
    Ok(())
}

fn video_nodes(supervisor: &mut Supervisor, until: Instant) -> Result<Option<HashSet<u64>>> {
    let dump = supervisor.run("pw-dump", ["-N"], until)?;
    parse_video_nodes(&dump.stdout)
}

fn parse_video_nodes(dump: &[u8]) -> Result<Option<HashSet<u64>>> {
    // PipeWire 1.0.x can emit partial JSON when nodes disappear mid-snapshot.
    let Ok(objects) = serde_json::from_slice::<Vec<Value>>(dump) else { return Ok(None) };
    objects
        .iter()
        .filter(|obj| obj["type"] == "PipeWire:Interface:Node")
        .map(|obj| &obj["info"]["props"])
        .filter(|props| {
            props["media.class"].as_str().is_some_and(|class| {
                class.starts_with("Video/Source") || matches!(class, "Stream/Output/Video" | "Stream/Input/Video")
            })
        })
        .map(|props| {
            let serial = &props["object.serial"];
            serial.as_u64().or_else(|| serial.as_str()?.parse().ok()).context("missing PipeWire video node serial")
        })
        .collect::<Result<_>>()
        .map(Some)
}

fn capture_screen(supervisor: &mut Supervisor, until: Instant, path: &Path) -> Result<Frame> {
    supervisor.run("grim", [OsStr::new("-t"), OsStr::new("ppm"), path.as_os_str()], until)?;
    parse_ppm(&fs::read(path)?)
}

fn close_gui(supervisor: &mut Supervisor, pid: i32, until: Instant) -> Result<()> {
    let command = format!(r#"[pid={pid} title="^opendyv - Skydive Launcher$"] kill"#);
    supervisor.run("swaymsg", ["--raw", &command], until)?;
    Ok(())
}

fn verify_wayland_h264_capture(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
    // Capture 5 paced frames at 2 fps (keyframe_interval = 4 -> exact IDR frames at indices 0 and 4)
    // over XDG Desktop Portal ScreenCast + PipeWire at native 1280x720, proving sustained live
    // PipeWire buffer delivery (>= 3 distinct source frames) and verified portal/PipeWire teardown
    // before process exit, plus downscaled 640x360.
    let full = probe_capture_paced(supervisor, WIDTH, 2, 5, 150, deadline(context.timeout)?)?;
    supervisor.check_daemons()?;
    validate_wayland_capture_probe(&full, (WIDTH, HEIGHT), 5, &[0, 4], 3, 3)?;
    (context.say)(&format!(
        "capture (H264ScreenCapturer {} {}x{}): {} frames (+{} live source frames, +{} in final interval, \
         {} IDR independently decoded, SPS profile={} flags={:#04x} level={}, portal+PipeWire teardown verified), {}",
        full.backend,
        full.decoded_width,
        full.decoded_height,
        full.frames_decoded,
        full.source_frames_delta.unwrap_or(0),
        full.late_source_frames_delta.unwrap_or(0),
        full.independent_keyframe_decodes,
        full.sps_profile_idc,
        full.sps_constraint_flags,
        full.sps_level_idc,
        full.comparison_summary,
    ));

    let scaled = probe_capture_paced(supervisor, WIDTH / 2, 4, 2, 150, deadline(context.timeout)?)?;
    supervisor.check_daemons()?;
    validate_wayland_capture_probe(&scaled, (WIDTH / 2, HEIGHT / 2), 2, &[0], 1, 1)?;
    (context.say)(&format!(
        "capture (H264ScreenCapturer {} downscaled {}x{}): {} frames (+{} live source frames, +{} in final interval, \
         SPS profile={} flags={:#04x} level={}, portal+PipeWire teardown verified), {}",
        scaled.backend,
        scaled.decoded_width,
        scaled.decoded_height,
        scaled.frames_decoded,
        scaled.source_frames_delta.unwrap_or(0),
        scaled.late_source_frames_delta.unwrap_or(0),
        scaled.sps_profile_idc,
        scaled.sps_constraint_flags,
        scaled.sps_level_idc,
        scaled.comparison_summary,
    ));
    Ok(())
}

fn validate_wayland_capture_probe(
    probe: &CaptureProbe,
    expected_dims: (u32, u32),
    expected_frames: usize,
    expected_keyframes: &[usize],
    min_source_frames: u64,
    min_progress_intervals: usize,
) -> Result<()> {
    if probe.backend != "wayland-pipewire" {
        bail!("expected capture backend \"wayland-pipewire\", got {:?}", probe.backend);
    }
    if probe.coordinate_space != DisplayCoordinateSpace::Logical {
        bail!("expected DisplayCoordinateSpace::Logical on Wayland capture, got {:?}", probe.coordinate_space);
    }
    if probe.display.name != OUTPUT || probe.display.width != WIDTH || probe.display.height != HEIGHT {
        bail!("unexpected Wayland capture display metadata: {:?}", probe.display);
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
    if probe.source_frames_delta.unwrap_or(0) < min_source_frames {
        bail!(
            "expected PipeWire source frame sequence to advance by at least {min_source_frames} during paced capture, \
             got delta={:?} (total={:?})",
            probe.source_frames_delta,
            probe.source_frames_received
        );
    }
    if probe.late_source_frames_delta.unwrap_or(0) < 1 {
        bail!(
            "expected PipeWire source frame sequence to keep advancing into the final paced interval, \
             got late_delta={:?} (intervals_with_progress={:?})",
            probe.late_source_frames_delta,
            probe.intervals_with_source_progress
        );
    }
    if probe.intervals_with_source_progress.unwrap_or(0) < min_progress_intervals {
        bail!(
            "expected PipeWire source frame sequence to advance across at least {min_progress_intervals} paced interval(s), \
             got {:?} (late_delta={:?})",
            probe.intervals_with_source_progress,
            probe.late_source_frames_delta
        );
    }
    if probe.active_pipewire_graph_observed != Some(true) {
        bail!(
            "expected active portal producer and consumer PipeWire objects to be observed before stop(), got {:?}",
            probe.active_pipewire_graph_observed
        );
    }
    if probe.teardown_verified != Some(true) {
        bail!(
            "expected verified XDG Desktop Portal Session::Close() teardown before process exit, got {:?}",
            probe.teardown_verified
        );
    }
    if probe.remaining_pipewire_streams != Some(0) {
        bail!("PipeWire capture stream remained active after stop(): {:?}", probe.remaining_pipewire_streams);
    }
    if probe.cells_checked != opendyv_lab::fiducial::COLUMNS * opendyv_lab::fiducial::ROWS
        || probe.cells_mismatched != 0
    {
        bail!("decoded H.264 fiducial mismatch: {}", probe.comparison_summary);
    }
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
    wayland_display: &str,
) -> Result<PortalWaylandRelay> {
    let wlr = config_home.join("xdg-desktop-portal-wlr");
    fs::create_dir_all(&wlr)?;
    fs::write(wlr.join("config"), format!("[screencast]\noutput_name={OUTPUT}\nchooser_type=none\nmax_fps=10\n"))?;
    let portals = config_home.join("xdg-desktop-portal");
    fs::create_dir_all(&portals)?;
    fs::write(
        portals.join("sway-portals.conf"),
        "[preferred]\ndefault=wlr\norg.freedesktop.impl.portal.ScreenCast=wlr\norg.freedesktop.impl.portal.Screenshot=wlr\n",
    )?;

    // Ubuntu 24.04 ships xdg-desktop-portal-wlr 0.7.1, which rejects headless pixman wlroots
    // outputs because it checks `screencopy_frame_info[DMABUF].format != 0` unconditionally even
    // though its PipeWire stream subsequently runs over WL_SHM. Expose a private Wayland socket
    // solely to `dbus-daemon` (which activates xdg-desktop-portal-wlr) that supplies the missing
    // `linux_dmabuf` format hint during pixman screencopy negotiation; opendyv-lab and
    // probe-capture still talk directly to sway's unmodified Wayland socket.
    let portal_wayland = "wayland-portal";
    let relay = PortalWaylandRelay::start(runtime.join(portal_wayland), runtime.join(wayland_display))?;

    let bus = runtime.join("bus");
    let address = format!("--address=unix:path={}", bus.display());
    supervisor.start_with(
        "dbus-daemon",
        "dbus-daemon",
        ["--session", "--nofork", "--nopidfile", "--nosyslog", address.as_str()],
        &[("WAYLAND_DISPLAY", portal_wayland)],
        None,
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
    Ok(relay)
}

#[derive(Default)]
struct ScreencopyFrameProbe {
    shm: Option<(u32, u32, u32)>,
    saw_dmabuf: bool,
}

#[derive(Default)]
struct ScreencopyShimState {
    registry_oids: HashSet<u32>,
    screencopy_globals: HashSet<u32>,
    manager_oids: HashSet<u32>,
    frames: HashMap<u32, ScreencopyFrameProbe>,
}

impl ScreencopyShimState {
    fn drm_fourcc_from_wl_shm(wl_shm_fmt: u32) -> u32 {
        match wl_shm_fmt {
            0 => u32::from_le_bytes(*b"AR24"),
            1 => u32::from_le_bytes(*b"XR24"),
            other => other,
        }
    }

    fn read_u32(msg: &[u8], off: usize) -> Option<u32> {
        Some(u32::from_le_bytes(msg.get(off..off + 4)?.try_into().ok()?))
    }

    fn read_wl_str(msg: &[u8], off: usize) -> Option<(&[u8], usize)> {
        let len = Self::read_u32(msg, off)? as usize;
        if len == 0 {
            return None;
        }
        let start = off.checked_add(4)?;
        let end = start.checked_add(len)?;
        let bytes = msg.get(start..end - 1)?;
        let padded = (len + 3) & !3;
        Some((bytes, start.checked_add(padded)?))
    }

    fn process_client_message(&mut self, msg: &[u8], out: &mut Vec<u8>) {
        let (Some(oid), Some(size_op)) = (Self::read_u32(msg, 0), Self::read_u32(msg, 4)) else {
            out.extend_from_slice(msg);
            return;
        };
        let op = size_op & 0xffff;
        if oid == 1 && op == 1 {
            // wl_display::get_registry(new_id)
            if let Some(reg_id) = Self::read_u32(msg, 8) {
                self.registry_oids.insert(reg_id);
            }
        } else if self.registry_oids.contains(&oid) && op == 0 {
            // wl_registry::bind(name: u32, interface: string, version: u32, id: new_id)
            if let Some(name) = Self::read_u32(msg, 8)
                && let Some((iface, after_str)) = Self::read_wl_str(msg, 12)
                && let Some(new_id) = Self::read_u32(msg, after_str + 4)
                && (self.screencopy_globals.contains(&name) || iface == b"zwlr_screencopy_manager_v1")
            {
                self.manager_oids.insert(new_id);
            }
        } else if self.manager_oids.contains(&oid) && (op == 0 || op == 1) {
            // zwlr_screencopy_manager_v1::capture_output / capture_output_region(frame: new_id, ...)
            if let Some(frame_id) = Self::read_u32(msg, 8) {
                self.frames.insert(frame_id, ScreencopyFrameProbe::default());
            }
        } else if self.frames.contains_key(&oid) && op == 2 && msg.len() == 12 {
            // Headless sway does not generate synthetic damage on a static fiducial screen, so
            // `copy_with_damage` (op 2) stalls on back-to-back portal sessions. Rewrite it to
            // unconditional `copy` (op 0); `max_fps=10` in xdg-desktop-portal-wlr paces frames.
            out.extend_from_slice(&oid.to_le_bytes());
            out.extend_from_slice(&(12u32 << 16).to_le_bytes());
            out.extend_from_slice(&msg[8..12]);
            return;
        }
        out.extend_from_slice(msg);
    }

    fn process_server_message(&mut self, msg: &[u8], out: &mut Vec<u8>) {
        let (Some(oid), Some(size_op)) = (Self::read_u32(msg, 0), Self::read_u32(msg, 4)) else {
            out.extend_from_slice(msg);
            return;
        };
        let op = size_op & 0xffff;
        if oid == 1 && op == 1 {
            // wl_display::delete_id(id)
            if let Some(deleted) = Self::read_u32(msg, 8) {
                self.registry_oids.remove(&deleted);
                self.manager_oids.remove(&deleted);
                self.frames.remove(&deleted);
            }
        } else if self.registry_oids.contains(&oid) && op == 0 {
            // wl_registry::global(name, interface, version)
            if let Some(name) = Self::read_u32(msg, 8)
                && let Some((iface, _)) = Self::read_wl_str(msg, 12)
                && iface == b"zwlr_screencopy_manager_v1"
            {
                self.screencopy_globals.insert(name);
            }
        } else if let Some(probe) = self.frames.get_mut(&oid) {
            match op {
                0 if msg.len() == 24 => {
                    if let (Some(fmt), Some(w), Some(h)) =
                        (Self::read_u32(msg, 8), Self::read_u32(msg, 12), Self::read_u32(msg, 16))
                        && w > 0
                        && h > 0
                    {
                        probe.shm = Some((Self::drm_fourcc_from_wl_shm(fmt), w, h));
                    }
                }
                5 => {
                    probe.saw_dmabuf = true;
                }
                6 if msg.len() == 8 => {
                    if !probe.saw_dmabuf
                        && let Some((drm_fmt, w, h)) = probe.shm
                    {
                        // zwlr_screencopy_frame_v1::linux_dmabuf(format, width, height)
                        let header = (20u32 << 16) | 5;
                        for word in [oid, header, drm_fmt, w, h] {
                            out.extend_from_slice(&word.to_le_bytes());
                        }
                    }
                }
                _ => {}
            }
        }
        out.extend_from_slice(msg);
    }
}

struct PortalWaylandRelay {
    socket_path: PathBuf,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl PortalWaylandRelay {
    fn start(socket_path: PathBuf, target_path: PathBuf) -> Result<Self> {
        let _ = fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path)
            .with_context(|| format!("cannot bind portal Wayland relay at {}", socket_path.display()))?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_accept = Arc::clone(&stop);
        let accept_thread = std::thread::Builder::new()
            .name("portal-wl-relay".into())
            .spawn(move || {
                let mut children = Vec::new();
                while !stop_accept.load(Ordering::Acquire) {
                    let mut pfd = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                    // SAFETY: `pfd` points to a single initialized `pollfd`.
                    let rc = unsafe { libc::poll(&mut pfd, 1, 50) };
                    if rc <= 0 {
                        continue;
                    }
                    match listener.accept() {
                        Ok((client, _)) => {
                            let target = target_path.clone();
                            let stop_conn = Arc::clone(&stop_accept);
                            if let Ok(handle) = std::thread::Builder::new()
                                .name("portal-wl-conn".into())
                                .spawn(move || relay_wayland_connection(client, &target, &stop_conn))
                            {
                                children.push(handle);
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                        Err(_) => break,
                    }
                }
                for child in children {
                    let _ = child.join();
                }
            })
            .context("cannot spawn portal Wayland relay thread")?;
        Ok(Self { socket_path, stop, accept_thread: Some(accept_thread) })
    }
}

impl Drop for PortalWaylandRelay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

fn connect_unix_nonblocking(target_path: &Path, stop: &AtomicBool, timeout: Duration) -> io::Result<UnixStream> {
    use std::os::unix::ffi::OsStrExt;
    let bytes = target_path.as_os_str().as_bytes();
    // SAFETY: socket returns a new fd or -1 on error; wrapped immediately in OwnedFd.
    let raw_fd =
        unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_fd` was created above and is owned exclusively here.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    // SAFETY: `sockaddr_un` is a plain C struct safe to zero-initialize.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    if bytes.is_empty() || bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid Wayland socket path"));
    }
    for (dst, &src) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *dst = src as libc::c_char;
    }
    let addr_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;

    let deadline = Instant::now() + timeout;
    loop {
        if stop.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "relay stopped during connect"));
        }
        // SAFETY: `addr` is initialized for `addr_len` bytes and `fd` is a valid AF_UNIX socket.
        let rc = unsafe { libc::connect(fd.as_raw_fd(), (&raw const addr).cast::<libc::sockaddr>(), addr_len) };
        if rc == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        let raw = err.raw_os_error();
        if raw == Some(libc::EAGAIN) {
            // On Linux AF_UNIX, EAGAIN means the listener backlog is full and `connect()` must be
            // retried rather than assuming `poll(POLLOUT)` completed the connection.
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out connecting to Wayland socket"));
            }
            std::thread::sleep(remaining.min(Duration::from_millis(20)));
            continue;
        }
        if raw != Some(libc::EINPROGRESS) {
            return Err(err);
        }
        loop {
            if stop.load(Ordering::Acquire) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "relay stopped during connect"));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out connecting to Wayland socket"));
            }
            let step_ms = remaining.min(Duration::from_millis(50)).as_millis().clamp(1, i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
            // SAFETY: `pfd` points to one initialized `pollfd`.
            let prc = unsafe { libc::poll(&mut pfd, 1, step_ms) };
            if prc < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(io::Error::last_os_error());
            }
            if prc == 0 {
                continue;
            }
            let mut so_error: libc::c_int = 0;
            let mut opt_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            // SAFETY: `so_error` and `opt_len` are valid initialized stack pointers.
            let grc = unsafe {
                libc::getsockopt(
                    fd.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_ERROR,
                    (&raw mut so_error).cast::<libc::c_void>(),
                    &raw mut opt_len,
                )
            };
            if grc != 0 {
                return Err(io::Error::last_os_error());
            }
            if so_error != 0 {
                return Err(io::Error::from_raw_os_error(so_error));
            }
            // Confirm the socket is actually connected before handing it back.
            // SAFETY: `peer` is a plain C struct safe to zero-initialize.
            let mut peer: libc::sockaddr_un = unsafe { std::mem::zeroed() };
            let mut peer_len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
            // SAFETY: `peer` and `peer_len` point to valid initialized stack storage.
            let peer_rc = unsafe {
                libc::getpeername(fd.as_raw_fd(), (&raw mut peer).cast::<libc::sockaddr>(), &raw mut peer_len)
            };
            if peer_rc == 0 {
                return Ok(UnixStream::from(fd));
            }
            let peer_err = io::Error::last_os_error();
            if peer_err.raw_os_error() == Some(libc::ENOTCONN) {
                break;
            }
            return Err(peer_err);
        }
    }
    Ok(UnixStream::from(fd))
}

fn relay_wayland_connection(client: UnixStream, target_path: &Path, stop: &AtomicBool) {
    let Ok(server) = connect_unix_nonblocking(target_path, stop, Duration::from_secs(2)) else {
        return;
    };
    if client.set_nonblocking(true).is_err() {
        return;
    }
    let mut state = ScreencopyShimState::default();
    let mut c2s_buf = Vec::new();
    let mut s2c_buf = Vec::new();
    let mut pending_c2s_fds: Vec<OwnedFd> = Vec::new();
    let mut pending_s2c_fds: Vec<OwnedFd> = Vec::new();
    let mut scratch = [0u8; 16 * 1024];

    while !stop.load(Ordering::Acquire) {
        let mut pfds = [
            libc::pollfd { fd: client.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: server.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: `pfds` points to two initialized `pollfd` structs.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, 50) };
        if rc < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if rc == 0 {
            continue;
        }

        if (pfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            match recv_with_fds(client.as_raw_fd(), &mut scratch) {
                Ok((0, fds)) if fds.is_empty() => break,
                Ok((n, fds)) => {
                    c2s_buf.extend_from_slice(&scratch[..n]);
                    pending_c2s_fds.extend(fds);
                    let mut out = Vec::with_capacity(c2s_buf.len());
                    drain_wayland_messages(&mut c2s_buf, |msg| {
                        state.process_client_message(msg, &mut out);
                    });
                    // Queue SCM_RIGHTS fds until at least one complete Wayland message is ready so
                    // fragmented FD-bearing messages never inject extra bytes into the stream.
                    if !out.is_empty() {
                        let fds_to_send = std::mem::take(&mut pending_c2s_fds);
                        if send_all_with_fds(server.as_raw_fd(), &out, &fds_to_send, stop).is_err() {
                            break;
                        }
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
        }

        if (pfds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            match recv_with_fds(server.as_raw_fd(), &mut scratch) {
                Ok((0, fds)) if fds.is_empty() => break,
                Ok((n, fds)) => {
                    s2c_buf.extend_from_slice(&scratch[..n]);
                    pending_s2c_fds.extend(fds);
                    let mut out = Vec::with_capacity(s2c_buf.len() + 32);
                    drain_wayland_messages(&mut s2c_buf, |msg| {
                        state.process_server_message(msg, &mut out);
                    });
                    if !out.is_empty() {
                        let fds_to_send = std::mem::take(&mut pending_s2c_fds);
                        if send_all_with_fds(client.as_raw_fd(), &out, &fds_to_send, stop).is_err() {
                            break;
                        }
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
        }
    }
}

fn drain_wayland_messages(buf: &mut Vec<u8>, mut on_msg: impl FnMut(&[u8])) {
    let mut consumed = 0usize;
    while buf.len() - consumed >= 8 {
        let size_op = u32::from_le_bytes(buf[consumed + 4..consumed + 8].try_into().unwrap());
        let size = (size_op >> 16) as usize;
        if size < 8 || buf.len() - consumed < size {
            break;
        }
        on_msg(&buf[consumed..consumed + size]);
        consumed += size;
    }
    if consumed > 0 {
        buf.drain(..consumed);
    }
}

fn recv_with_fds(fd: RawFd, buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
    // Use `cmsghdr`-aligned storage so `CMSG_FIRSTHDR` / `CMSG_NXTHDR` dereferences are always aligned.
    // SAFETY: `cmsghdr` is a plain C struct safe to zero-initialize.
    let mut cmsg_space: [libc::cmsghdr; 32] = unsafe { std::mem::zeroed() };
    let cmsg_bytes = std::mem::size_of_val(&cmsg_space);
    // SAFETY: zero-initializing `msghdr` and setting valid pointers for the duration of `recvmsg`.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_space.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_bytes;

    let n = loop {
        // SAFETY: `msg` points to valid buffers owned by this stack frame.
        let rc = unsafe { libc::recvmsg(fd, &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        break rc as usize;
    };

    let mut fds = Vec::new();
    // SAFETY: `CMSG_FIRSTHDR` / `CMSG_NXTHDR` iterate valid control messages written by `recvmsg`.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data_ptr = libc::CMSG_DATA(cmsg);
                let header_len = libc::CMSG_LEN(0) as usize;
                let data_len = ((*cmsg).cmsg_len).saturating_sub(header_len);
                let count = data_len / std::mem::size_of::<RawFd>();
                for idx in 0..count {
                    let mut raw_fd: RawFd = 0;
                    std::ptr::copy_nonoverlapping(
                        data_ptr.add(idx * std::mem::size_of::<RawFd>()),
                        (&raw mut raw_fd).cast::<u8>(),
                        std::mem::size_of::<RawFd>(),
                    );
                    fds.push(OwnedFd::from_raw_fd(raw_fd));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    Ok((n, fds))
}

fn send_all_with_fds(fd: RawFd, data: &[u8], fds: &[OwnedFd], stop: &AtomicBool) -> io::Result<()> {
    if data.is_empty() {
        return Ok(());
    }
    let mut sent = 0usize;
    let mut fds_sent = fds.is_empty();
    let raw_fds: Vec<RawFd> = fds.iter().map(AsRawFd::as_raw_fd).collect();

    while sent < data.len() {
        if stop.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "relay stopped during write"));
        }
        let slice = &data[sent..];
        let mut iov = libc::iovec { iov_base: slice.as_ptr() as *mut libc::c_void, iov_len: slice.len() };
        // SAFETY: `msghdr` is zero-initialized and populated with valid stack pointers.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;

        let mut cmsg_buf: Vec<libc::cmsghdr> = Vec::new();
        if !fds_sent {
            let fds_bytes = raw_fds.len() * std::mem::size_of::<RawFd>();
            // SAFETY: `CMSG_SPACE` and `CMSG_LEN` compute standard alignment-padded sizes.
            let space = unsafe { libc::CMSG_SPACE(fds_bytes as u32) } as usize;
            let hdr_count = space.div_ceil(std::mem::size_of::<libc::cmsghdr>()).max(1);
            // SAFETY: `cmsghdr` is a plain C struct safe to zero-initialize.
            cmsg_buf.resize_with(hdr_count, || unsafe { std::mem::zeroed() });
            msg.msg_control = cmsg_buf.as_mut_ptr().cast();
            msg.msg_controllen = space;
            // SAFETY: `cmsg_buf` is `cmsghdr`-aligned and has at least `CMSG_SPACE(fds_bytes)` bytes.
            unsafe {
                let cmsg = libc::CMSG_FIRSTHDR(&msg);
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(fds_bytes as u32) as usize;
                std::ptr::copy_nonoverlapping(raw_fds.as_ptr().cast::<u8>(), libc::CMSG_DATA(cmsg), fds_bytes);
            }
        }

        // SAFETY: `msg` references stack-owned buffers valid for the duration of `sendmsg`.
        let rc = unsafe { libc::sendmsg(fd, &msg, libc::MSG_NOSIGNAL) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                let mut pfd = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
                // SAFETY: `pfd` points to one initialized `pollfd`.
                let prc = unsafe { libc::poll(&mut pfd, 1, 50) };
                if prc < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    return Err(io::Error::last_os_error());
                }
                continue;
            }
            return Err(err);
        }
        sent += rc as usize;
        fds_sent = true;
    }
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
    xkb_state: xkb::State,
    last_mods: (u32, u32, u32, u32),
    started: Instant,
}

impl VirtualInput {
    fn connect(socket: &Path, dir: &Path) -> Result<(Self, PathBuf, u32)> {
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
            Self { queue, pointer, keyboard, xkb_state, last_mods: (0, 0, 0, 0), started: Instant::now() },
            path,
            keymap_len,
        ))
    }

    fn time(&self) -> u32 {
        self.started.elapsed().as_millis() as u32
    }

    fn sync(&mut self) -> Result<()> {
        self.queue.roundtrip(&mut Globals).context("lost the Wayland connection")?;
        Ok(())
    }

    fn key_evdev(&mut self, code: u32, pressed: bool) -> Result<(u32, u32, u32, u32)> {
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
        }
        self.sync()?;
        Ok(mods)
    }

    fn pointer_to(&mut self, x: f64, y: f64) -> Result<()> {
        let ux = x.round().clamp(0.0, f64::from(WIDTH)) as u32;
        let uy = y.round().clamp(0.0, f64::from(HEIGHT)) as u32;
        self.pointer.motion_absolute(self.time(), ux, uy, WIDTH, HEIGHT);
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

    fn click_left(&mut self) -> Result<()> {
        self.button_evdev(BTN_LEFT, true)?;
        self.button_evdev(BTN_LEFT, false)
    }

    fn scroll_discrete(&mut self, dx_120: i32, dy_120: i32) -> Result<()> {
        let emit_axis = |this: &mut Self, axis: Axis, ticks: i32| -> Result<()> {
            if ticks == 0 {
                return Ok(());
            }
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

    fn wheel_up(&mut self) -> Result<()> {
        self.scroll_discrete(0, -120)
    }

    fn tap_a(&mut self) -> Result<()> {
        self.key_evdev(KEY_A, true)?;
        self.key_evdev(KEY_A, false)?;
        Ok(())
    }

    fn shift_tap_a(&mut self) -> Result<()> {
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
    jobs: Sender<WorkerJob>,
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

struct InputWorker {
    handle: InputHandle,
    keymap_path: PathBuf,
    keymap_len: u32,
    timeout: Duration,
}

impl InputWorker {
    fn connect(supervisor: &mut Supervisor, socket: PathBuf, timeout: Duration) -> Result<Self> {
        let dir = supervisor.dir().to_owned();
        let (jobs, requests) = mpsc::channel::<WorkerJob>();
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(PathBuf, u32)>>(1);
        std::thread::Builder::new().name("wayland-input".into()).spawn(move || {
            let (mut input, keymap_path, keymap_len) = match VirtualInput::connect(&socket, &dir) {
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
        let (keymap_path, keymap_len) =
            supervisor.wait_for(timeout, "the Wayland input worker to connect", |_, _| match init_rx.try_recv() {
                Ok(result) => result.map(Some),
                Err(TryRecvError::Empty) => Ok(None),
                Err(TryRecvError::Disconnected) => anyhow::bail!("Wayland input worker stopped"),
            })?;
        Ok(Self { handle: InputHandle { jobs }, keymap_path, keymap_len, timeout })
    }

    fn handle(&self) -> InputHandle {
        self.handle.clone()
    }

    fn keymap_path(&self) -> &Path {
        &self.keymap_path
    }

    fn keymap_len(&self) -> u32 {
        self.keymap_len
    }

    fn sync(&self, supervisor: &mut Supervisor) -> Result<()> {
        self.send(supervisor, VirtualInput::sync)
    }

    fn send(
        &self,
        supervisor: &mut Supervisor,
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

impl Injector for InputWorker {
    fn name(&self) -> &'static str {
        "wlroots virtual pointer and keyboard"
    }

    fn pointer_to(&mut self, supervisor: &mut Supervisor, x: f64, y: f64) -> Result<()> {
        self.send(supervisor, move |input| input.pointer_to(x, y))
    }

    fn click_left(&mut self, supervisor: &mut Supervisor) -> Result<()> {
        self.send(supervisor, VirtualInput::click_left)
    }

    fn wheel_up(&mut self, supervisor: &mut Supervisor) -> Result<()> {
        self.send(supervisor, VirtualInput::wheel_up)
    }

    fn tap_a(&mut self, supervisor: &mut Supervisor) -> Result<()> {
        self.send(supervisor, VirtualInput::tap_a)
    }

    fn shift_tap_a(&mut self, supervisor: &mut Supervisor) -> Result<()> {
        self.send(supervisor, VirtualInput::shift_tap_a)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceLifecycleEvent {
    Created,
    Ready,
    StartEmulating,
    StopEmulating,
    Closed,
}

#[derive(Debug, Default, Clone)]
struct EisSessionTrace {
    devices: HashMap<String, Vec<DeviceLifecycleEvent>>,
    disconnects: usize,
    drain_requested: Arc<AtomicBool>,
}

impl EisSessionTrace {
    fn record_device(&mut self, name: &str, ev: DeviceLifecycleEvent) {
        self.devices.entry(name.to_owned()).or_default().push(ev);
    }

    fn is_settled(&self) -> bool {
        self.disconnects > 0
    }
}

fn verify_eis_lifecycle_traces(traces: &[EisSessionTrace], expected_sessions: usize) -> Result<()> {
    ensure!(
        traces.len() == expected_sessions,
        "expected {expected_sessions} active EIS sessions, observed {}: {traces:?}",
        traces.len()
    );
    let expected_seq = [
        DeviceLifecycleEvent::Created,
        DeviceLifecycleEvent::Ready,
        DeviceLifecycleEvent::StartEmulating,
        DeviceLifecycleEvent::StopEmulating,
        DeviceLifecycleEvent::Closed,
    ];
    for (idx, trace) in traces.iter().enumerate() {
        ensure!(
            trace.disconnects == 1,
            "EIS session #{idx} expected exactly 1 Disconnect, got {}: {trace:?}",
            trace.disconnects
        );
        for dev_name in ["lab-virtual-pointer", "lab-virtual-keyboard"] {
            let seq = trace
                .devices
                .get(dev_name)
                .with_context(|| format!("EIS session #{idx} missing lifecycle for {dev_name}: {trace:?}"))?;
            ensure!(
                seq.as_slice() == expected_seq,
                "EIS session #{idx} device {dev_name} had unexpected lifecycle {seq:?}, expected {expected_seq:?}"
            );
        }
    }
    Ok(())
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

/// In-lab EIS v3 server listening on `$LIBEI_SOCKET` and forwarding pointer, button, wheel, and
/// keyboard events into sway's persistent wlroots virtual pointer and virtual keyboard.
struct EisBridge {
    socket_path: PathBuf,
    stop: Arc<AtomicBool>,
    stats: Arc<EisBridgeStats>,
    sync_tx: mpsc::Sender<mpsc::SyncSender<()>>,
    accept_thread: Option<JoinHandle<()>>,
}

impl EisBridge {
    fn start(socket_path: PathBuf, input: InputHandle, keymap_path: PathBuf, keymap_len: u32) -> Result<Self> {
        let _ = fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path)
            .with_context(|| format!("cannot bind lab EIS bridge socket {}", socket_path.display()))?;
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(EisBridgeStats::default());
        let (sync_tx, sync_rx) = mpsc::channel::<mpsc::SyncSender<()>>();
        let stop_accept = Arc::clone(&stop);
        let stats_accept = Arc::clone(&stats);

        let accept_thread = std::thread::Builder::new()
            .name("lab-eis-bridge".into())
            .spawn(move || {
                let mut children = Vec::new();
                let mut drain_accepts = || -> bool {
                    loop {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                stats_accept.connections.fetch_add(1, Ordering::SeqCst);
                                stats_accept.active_conns.fetch_add(1, Ordering::SeqCst);
                                let input_conn = input.clone();
                                let km_path = keymap_path.clone();
                                let stop_conn = Arc::clone(&stop_accept);
                                let stats_conn = Arc::clone(&stats_accept);
                                match std::thread::Builder::new().name("lab-eis-conn".into()).spawn(move || {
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
            .context("cannot spawn lab EIS bridge thread")?;

        Ok(Self { socket_path, stop, stats, sync_tx, accept_thread: Some(accept_thread) })
    }

    fn drain_input(&self, supervisor: &mut Supervisor, timeout: Duration) -> Result<()> {
        let pending: Vec<_> = self
            .stats
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|trace| !trace.is_settled())
            .map(|trace| Arc::clone(&trace.drain_requested))
            .collect();
        for request in &pending {
            request.store(true, Ordering::Release);
        }
        supervisor.wait_for(timeout, "pending EIS input to reach the compositor", |_, _| {
            Ok(pending.iter().all(|request| !request.load(Ordering::Acquire)).then_some(()))
        })
    }

    /// Forces the listener thread to drain all queued `accept()` calls, waits until every accepted
    /// connection handler has finished forwarding and exited, and returns `(connections, traces)`.
    fn sync_snapshot(&self, supervisor: &mut Supervisor, timeout: Duration) -> Result<(usize, Vec<EisSessionTrace>)> {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        self.sync_tx.send(ack_tx).map_err(|_| anyhow::anyhow!("lab EIS bridge listener stopped"))?;
        supervisor.wait_for(timeout, "lab EIS bridge to drain pending accepts", |_, _| match ack_rx.try_recv() {
            Ok(()) => Ok(Some(())),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => bail!("lab EIS bridge listener stopped"),
        })?;
        supervisor.wait_for(timeout, "lab EIS bridge connections to settle", |_, _| {
            if self.stats.active_conns.load(Ordering::SeqCst) > 0 {
                return Ok(None);
            }
            let traces = self.stats.sessions.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if traces.iter().all(EisSessionTrace::is_settled) {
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
    let mut keyboard_device: Option<reis::request::Device> = None;
    let mut last_echoed_mods = (0u32, 0u32, 0u32, 0u32);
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

    'outer: while !stop.load(Ordering::Acquire) {
        let mut pfd = libc::pollfd { fd: context.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        match poll_eis_input(&mut pfd, &drain_requested) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(_) => break,
        }
        if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
            break;
        }
        match context.read() {
            Ok(0) if (pfd.revents & libc::POLLHUP) != 0 => break,
            Ok(0) => continue,
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(_) => break,
        }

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
                        if active_devices.is_empty() {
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
                                        d.device().region(0, 0, WIDTH, HEIGHT, 1.0);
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
                                let km_file = File::open(keymap_path).ok();
                                let dev = bind.seat.add_device(
                                    Some("lab-virtual-keyboard"),
                                    eis::device::DeviceType::Virtual,
                                    kbd_caps,
                                    |d| {
                                        if let Some(ref f) = km_file
                                            && let Some(kbd) = d.interface::<eis::Keyboard>()
                                        {
                                            kbd.keymap(eis::keyboard::KeymapType::Xkb, keymap_len, f.as_fd());
                                        }
                                    },
                                );
                                record_device(session_idx, &dev, DeviceLifecycleEvent::Created);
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
                        record_device(session_idx, &ready.device, DeviceLifecycleEvent::Ready);
                        ready.device.resumed();
                        let _ = context.flush();
                    }
                    EisRequest::DeviceStartEmulating(ev) => {
                        record_device(session_idx, &ev.device, DeviceLifecycleEvent::StartEmulating);
                    }
                    EisRequest::DeviceStopEmulating(ev) => {
                        record_device(session_idx, &ev.device, DeviceLifecycleEvent::StopEmulating);
                    }
                    EisRequest::DeviceClosed(ev) => {
                        record_device(session_idx, &ev.device, DeviceLifecycleEvent::Closed);
                    }
                    EisRequest::PointerMotionAbsolute(m) => {
                        let (x, y) = (f64::from(m.dx_absolute), f64::from(m.dy_absolute));
                        let _ = input.exec_interruptible(Duration::from_secs(2), stop, move |v| v.pointer_to(x, y));
                    }
                    EisRequest::PointerMotion(m) => {
                        let (dx, dy) = (f64::from(m.dx), f64::from(m.dy));
                        let _ =
                            input.exec_interruptible(Duration::from_secs(2), stop, move |v| v.pointer_relative(dx, dy));
                    }
                    EisRequest::Button(b) => {
                        let code = b.button;
                        let pressed = b.state == eis::button::ButtonState::Press;
                        let _ = input
                            .exec_interruptible(Duration::from_secs(2), stop, move |v| v.button_evdev(code, pressed));
                    }
                    EisRequest::ScrollDiscrete(s) => {
                        let (dx, dy) = (s.discrete_dx, s.discrete_dy);
                        let _ =
                            input.exec_interruptible(Duration::from_secs(2), stop, move |v| v.scroll_discrete(dx, dy));
                    }
                    EisRequest::KeyboardKey(k) => {
                        let code = k.key;
                        let pressed = k.state == eis::keyboard::KeyState::Press;
                        if let Ok(mods) =
                            input.exec_interruptible(Duration::from_secs(2), stop, move |v| v.key_evdev(code, pressed))
                            && mods != last_echoed_mods
                        {
                            last_echoed_mods = mods;
                            if let Some(ref kbd_dev) = keyboard_device
                                && let Some(kbd) = kbd_dev.interface::<eis::Keyboard>()
                            {
                                converter.handle().with_next_serial(|serial| {
                                    kbd.modifiers(serial, mods.0, mods.1, mods.2, mods.3);
                                });
                            }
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
        let _ = context.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_pipewire_snapshots_cannot_confirm_teardown() {
        assert_eq!(parse_video_nodes(br#"[{"type":"PipeWire:Interface:Node","#).unwrap(), None);
        let active = br#"[{"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Video/Source","object.serial":42}}}]"#;
        assert_eq!(parse_video_nodes(active).unwrap(), Some(HashSet::from([42])));
        assert_eq!(parse_video_nodes(br#"[{"type":"PipeWire:Interface:Core"}]"#).unwrap(), Some(HashSet::new()));
    }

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
    fn screencopy_shim_injects_dmabuf_hint_only_for_tracked_pixman_frames() {
        let mut shim = ScreencopyShimState::default();
        let wl_msg = |oid: u32, op: u16, words: &[u32]| -> Vec<u8> {
            let size = (8 + words.len() * 4) as u32;
            let mut buf = Vec::with_capacity(size as usize);
            buf.extend_from_slice(&oid.to_le_bytes());
            buf.extend_from_slice(&((size << 16) | u32::from(op)).to_le_bytes());
            for w in words {
                buf.extend_from_slice(&w.to_le_bytes());
            }
            buf
        };
        let wl_str_words = |s: &str| -> Vec<u32> {
            let bytes = s.as_bytes();
            let len = bytes.len() + 1;
            let padded = (len + 3) & !3;
            let mut raw = vec![0u8; padded];
            raw[..bytes.len()].copy_from_slice(bytes);
            let mut words = vec![len as u32];
            for chunk in raw.as_chunks::<4>().0 {
                words.push(u32::from_le_bytes(*chunk));
            }
            words
        };

        // Client gets registry id=2, server announces zwlr_screencopy_manager_v1 global name=24.
        let mut out = Vec::new();
        shim.process_client_message(&wl_msg(1, 1, &[2]), &mut out);
        let mut global_words = vec![24];
        global_words.extend(wl_str_words("zwlr_screencopy_manager_v1"));
        global_words.push(3);
        out.clear();
        shim.process_server_message(&wl_msg(2, 0, &global_words), &mut out);

        // Client binds global 24 to manager id=6, then captures output into frame id=10.
        let mut bind_words = vec![24];
        bind_words.extend(wl_str_words("zwlr_screencopy_manager_v1"));
        bind_words.extend([3, 6]);
        out.clear();
        shim.process_client_message(&wl_msg(2, 0, &bind_words), &mut out);
        shim.process_client_message(&wl_msg(6, 0, &[10, 1, 7]), &mut out);

        // Tracked frame receives buffer(XRGB8888=1, 1280, 720, 5120) then buffer_done without linux_dmabuf.
        out.clear();
        shim.process_server_message(&wl_msg(10, 0, &[1, 1280, 720, 5120]), &mut out);
        assert_eq!(out.len(), 24);
        out.clear();
        shim.process_server_message(&wl_msg(10, 6, &[]), &mut out);
        // Must emit linux_dmabuf(XR24, 1280, 720) (20 bytes) + original buffer_done (8 bytes).
        assert_eq!(out.len(), 28);
        assert_eq!(u32::from_le_bytes(out[0..4].try_into().unwrap()), 10);
        assert_eq!(u32::from_le_bytes(out[4..8].try_into().unwrap()), (20 << 16) | 5);
        assert_eq!(u32::from_le_bytes(out[8..12].try_into().unwrap()), u32::from_le_bytes(*b"XR24"));

        // copy_with_damage (op 2) on a tracked frame rewrites to unconditional copy (op 0).
        out.clear();
        shim.process_client_message(&wl_msg(10, 2, &[42]), &mut out);
        assert_eq!(out, wl_msg(10, 0, &[42]));

        // If compositor already emitted linux_dmabuf, buffer_done passes through unmodified.
        out.clear();
        shim.process_client_message(&wl_msg(6, 0, &[11, 1, 7]), &mut out);
        out.clear();
        shim.process_server_message(&wl_msg(11, 0, &[1, 1280, 720, 5120]), &mut out);
        shim.process_server_message(&wl_msg(11, 5, &[u32::from_le_bytes(*b"XR24"), 1280, 720]), &mut out);
        out.clear();
        shim.process_server_message(&wl_msg(11, 6, &[]), &mut out);
        assert_eq!(out.len(), 8);

        // Unrelated object id=99 is untouched in both directions.
        out.clear();
        shim.process_client_message(&wl_msg(99, 2, &[42]), &mut out);
        assert_eq!(out, wl_msg(99, 2, &[42]));
        out.clear();
        shim.process_server_message(&wl_msg(99, 0, &[1, 1280, 720, 5120]), &mut out);
        shim.process_server_message(&wl_msg(99, 6, &[]), &mut out);
        assert_eq!(out.len(), 32);
    }

    #[test]
    fn relay_preserves_fragmented_fd_bearing_messages_without_injecting_bytes() {
        let dir = crate::TestDir::new();
        let server_path = dir.join("server.sock");
        let proxy_path = dir.join("proxy.sock");
        let server_listener = UnixListener::bind(&server_path).unwrap();
        let relay = PortalWaylandRelay::start(proxy_path.clone(), server_path).unwrap();

        let client = UnixStream::connect(&proxy_path).unwrap();
        let (server, _) = server_listener.accept().unwrap();

        // Build a 16-byte Wayland message and send its first 4 bytes together with an SCM_RIGHTS
        // fd, followed by the remaining 12 bytes in a second send.
        let mut payload = Vec::new();
        payload.extend_from_slice(&5u32.to_le_bytes());
        payload.extend_from_slice(&(16u32 << 16).to_le_bytes());
        payload.extend_from_slice(&7u32.to_le_bytes());
        payload.extend_from_slice(&4096u32.to_le_bytes());

        let (pipe_r, _pipe_w) = io::pipe().unwrap();
        let stop = AtomicBool::new(false);
        let owned_r = OwnedFd::from(pipe_r);
        send_all_with_fds(client.as_raw_fd(), &payload[..4], &[owned_r], &stop).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        send_all_with_fds(client.as_raw_fd(), &payload[4..], &[], &stop).unwrap();

        let mut received = [0u8; 64];
        let (n, fds) = recv_with_fds(server.as_raw_fd(), &mut received).unwrap();
        assert_eq!(&received[..n], payload.as_slice(), "relay must not insert bytes before fragmented fd messages");
        assert_eq!(fds.len(), 1, "relay must preserve the attached SCM_RIGHTS fd");

        drop(client);
        drop(server);
        drop(relay);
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

    #[test]
    fn eis_lifecycle_verifier_requires_ordered_per_device_transitions() {
        let complete_seq = vec![
            DeviceLifecycleEvent::Created,
            DeviceLifecycleEvent::Ready,
            DeviceLifecycleEvent::StartEmulating,
            DeviceLifecycleEvent::StopEmulating,
            DeviceLifecycleEvent::Closed,
        ];
        let mut good = EisSessionTrace { disconnects: 1, ..Default::default() };
        good.devices.insert("lab-virtual-pointer".into(), complete_seq.clone());
        good.devices.insert("lab-virtual-keyboard".into(), complete_seq.clone());
        verify_eis_lifecycle_traces(std::slice::from_ref(&good), 1).unwrap();

        // Duplicated StopEmulating on pointer must not mask a missing StopEmulating on keyboard.
        let mut skewed = EisSessionTrace { disconnects: 1, ..Default::default() };
        skewed.devices.insert(
            "lab-virtual-pointer".into(),
            vec![
                DeviceLifecycleEvent::Created,
                DeviceLifecycleEvent::Ready,
                DeviceLifecycleEvent::StartEmulating,
                DeviceLifecycleEvent::StopEmulating,
                DeviceLifecycleEvent::StopEmulating,
                DeviceLifecycleEvent::Closed,
            ],
        );
        skewed.devices.insert(
            "lab-virtual-keyboard".into(),
            vec![
                DeviceLifecycleEvent::Created,
                DeviceLifecycleEvent::Ready,
                DeviceLifecycleEvent::StartEmulating,
                DeviceLifecycleEvent::Closed,
            ],
        );
        assert!(verify_eis_lifecycle_traces(std::slice::from_ref(&skewed), 1).is_err());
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
        let dir = crate::TestDir::new();
        let mut supervisor = Supervisor::new(&dir, Default::default()).unwrap();
        let sock = dir.join("test-eis.sock");
        let (jobs_tx, _jobs_rx) = mpsc::channel();
        let bridge = EisBridge::start(sock.clone(), InputHandle { jobs: jobs_tx }, dir.join("km"), 0).unwrap();

        // Connect and immediately drop before the accept thread may have woken from poll(25ms).
        let client = UnixStream::connect(&sock).unwrap();
        drop(client);

        let (conns, traces) = bridge.sync_snapshot(&mut supervisor, Duration::from_secs(2)).unwrap();
        assert_eq!(conns, 1, "sync_snapshot must drain queued accept() before returning connection count");
        assert!(traces.is_empty());
    }
}
