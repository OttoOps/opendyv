use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::ExitCode;
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use opendyv_lab::fiducial::{Cell, Pattern};
use opendyv_lab::mock::{MockPeer, SIGNALING_PATH, TBO_PRIMARY_PATH};
use opendyv_lab::privacy_check::{
    CurtainLifecycleBoundary, LiveMaskBoundary, LiveTransitionFrame, OpaqueMaskMode, PixelBox, ProtectedVideoGuard,
    assert_frame_dimensions, assert_opaque_masked_output, assert_region_masked_opaque, assert_video_drained_clean,
    centered_label_box, scan_magenta, verify_curtain_lifecycle, verify_live_mask_transition,
};
use opendyv_lab::record::{Button, Event};
use opendyv_platform::{
    DisplayInfo, DisplayServer, H264ScreenCapturer, NormalizedRect, PrivacyPolicy, PrivacyPolicyHandle, PrivacyProfile,
    ScreenGuards, WindowRect, ghost::bridge::InputWorker,
};
use opendyv_protocol::{ClientEvent, CommandBody, CommandKind, CommandPoint, parse_dsl_line};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::privacy::{
    DECOY_APP_ID, DECOY_TITLE, Desktop, EXPOSED_CELL_A, EXPOSED_CELL_B, EXPOSED_CELL_BOTTOM_LEFT, EXPOSED_CELL_RIGHT,
    ExpectedResult, MIN_POSITIVE_MAGENTA_RGB, MIN_POSITIVE_MAGENTA_YUV, MIN_PROTECTED_FRAMES_PER_SCALE, POS1_ORIGIN,
    POS1_SIZE, POS2_ORIGIN, POS2_SIZE, WireSession, cell_overlaps_decoy, decoy_interior_point, desktop_to_wire,
    make_empty_config_dir, scale_rect_to_frame, sway_opaque_label_boxes, verify_exposed_click,
    verify_exposed_fiducial_cells, verify_full_fiducial_frame, verify_no_title_or_token_disclosure,
    verify_sway_output_masked, wait_for_new_frames,
};
use super::{ScreenCapture, check_requests, expect_closed, verdict, wait_frame, with_mock};
use crate::capture::{compare_cells_except, compare_cells_tolerant};
use crate::expect::{self, LogTail};
use crate::picker::{run_picker_interactive, verify_x11_grabs_free};
use crate::supervisor::{Supervisor, deadline};
use crate::windows::{Rect, probe_windows};
use crate::{Context, H264_CELL_TOLERANCE, HEIGHT, WIDTH, probe_displays};

const LENS_FIDUCIAL_APP_ID: &str = "opendyv-lens-fiducial";
const LENS_FIDUCIAL_TITLE: &str = "OpenDyv Lens Target";

// Non-origin App Lens positions & sizes: both widths > 480 (so --max-width 480 exercises real
// triangle downscaling alongside native 1:1 encoding) and both native (640x320 -> 768x480) and
// downscaled (480x240 -> 480x300) cell seams align to even 4:2:0 chroma boundaries.
const LENS_POS1_ORIGIN: (i32, i32) = (120, 80);
const LENS_POS1_SIZE: (u32, u32) = (640, 320);
const LENS_DECOY1_ORIGIN: (i32, i32) = (323, 163);
const LENS_DECOY1_SIZE: (u32, u32) = (225, 153);

const LENS_POS2_ORIGIN: (i32, i32) = (420, 200);
const LENS_POS2_SIZE: (u32, u32) = (768, 480);
const LENS_DECOY2_ORIGIN: (i32, i32) = (623, 317);
const LENS_DECOY2_SIZE: (u32, u32) = (225, 153);

const SPOTLIGHT_FRAC: &str = "0,0,0.5,0.5";
// `MaskGeometry::spotlight` (`Axis::inward`) already rounds the visible quadrant inward by 2 px at
// both native 1280x720 and downscaled 640x360, so edge_pad=0 checks 100% of the requested exterior
// right up to its first exterior column and row.
const SPOTLIGHT_EDGE_PAD: u32 = 0;
const LIVE_MASK_FPS: u32 = 4;
// At fps=4, `H264ScreenCapturer` sets `keyframe_interval = fps * 2 = 8`, so periodic IDRs occur
// every 8 frames (1, 9, 17, ...).
const LIVE_MASK_KEYFRAME_INTERVAL: usize = (LIVE_MASK_FPS as usize) * 2;

#[derive(Debug, Serialize, Deserialize)]
struct GuardRequest {
    display: DisplayInfo,
    rect: [f64; 4],
    label: String,
}

/// Hidden helper subcommand (`opendyv-lab-smoke live-mask-guard`) run inside the supervisor's
/// isolated `$XDG_RUNTIME_DIR` so it publishes a real cross-process [`ScreenGuards::on_desktop`]
/// region guard without touching the host environment.
pub fn run_live_mask_guard() -> ExitCode {
    match live_mask_guard_main() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("live-mask-guard failed: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn live_mask_guard_main() -> Result<()> {
    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    let first = lines.next().context("live-mask-guard expected a JSON request on stdin")??;
    let req: GuardRequest = serde_json::from_str(&first).context("invalid GuardRequest JSON")?;
    let rect = NormalizedRect::new(req.rect[0], req.rect[1], req.rect[2], req.rect[3])
        .map_err(|err| anyhow::anyhow!("invalid guard rect: {err}"))?;

    let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, PrivacyPolicy::default())?;
    handle.share_guards(&ScreenGuards::on_desktop());
    let _guard = handle
        .guard(&req.display, rect, &req.label)
        .map_err(|reason| anyhow::anyhow!("failed to arm screen guard: {reason}"))?;

    let mut stdout = io::stdout().lock();
    writeln!(stdout, "armed")?;
    stdout.flush()?;

    // Hold the guard alive until the parent requests release or closes stdin.
    for line in lines {
        let line = line?;
        if line.trim() == "release" {
            break;
        }
    }
    Ok(())
}

fn remove_lab_screen_guards_dir(supervisor: &Supervisor) {
    if let Some(runtime) = supervisor.env("XDG_RUNTIME_DIR") {
        let dir = Path::new(runtime).join("opendyv-screen-guards");
        let _ = fs::remove_dir_all(dir);
    }
}

fn spawn_line_reader(pipe: io::PipeReader) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(pipe);
        let mut line = String::new();
        while let Ok(n) = reader.read_line(&mut line) {
            if n == 0 {
                break;
            }
            if tx.send(line.clone()).is_err() {
                break;
            }
            line.clear();
        }
    });
    rx
}

fn drain_stdout_to_eof(rx: &mpsc::Receiver<String>, captured: &mut String, until: Instant, what: &str) -> Result<()> {
    loop {
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("timed out draining stdout to EOF ({what})");
        }
        match rx.recv_timeout(remaining) {
            Ok(line) => captured.push_str(&line),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => bail!("timed out draining stdout to EOF ({what})"),
        }
    }
}

fn wait_stdout_contains(
    supervisor: &mut Supervisor,
    rx: &mpsc::Receiver<String>,
    captured: &mut String,
    needle: &str,
    wait: Duration,
    what: &str,
) -> Result<()> {
    supervisor.wait_for(wait, what, |sup, _| {
        sup.check_daemons()?;
        loop {
            match rx.try_recv() {
                Ok(line) => {
                    captured.push_str(&line);
                    if line.contains(needle) {
                        return Ok(Some(()));
                    }
                }
                Err(TryRecvError::Empty) => return Ok(None),
                Err(TryRecvError::Disconnected) => {
                    bail!("stdout closed before seeing {needle:?} ({what}); output so far: {captured:?}");
                }
            }
        }
    })
}

fn min_positive_thresholds(dims: (u32, u32)) -> (usize, usize) {
    if dims.0 >= WIDTH { (MIN_POSITIVE_MAGENTA_RGB, MIN_POSITIVE_MAGENTA_YUV) } else { (2_500, 500) }
}

fn normalized_rect_covering(bounds: Rect, pad_px: i32) -> [f64; 4] {
    let x0 = (bounds.0 - pad_px).clamp(0, WIDTH as i32 - 2);
    let y0 = (bounds.1 - pad_px).clamp(0, HEIGHT as i32 - 2);
    let x1 = (bounds.0 + bounds.2 as i32 + pad_px).clamp(x0 + 2, WIDTH as i32);
    let y1 = (bounds.1 + bounds.3 as i32 + pad_px).clamp(y0 + 2, HEIGHT as i32);
    [
        f64::from(x0) / f64::from(WIDTH),
        f64::from(y0) / f64::from(HEIGHT),
        f64::from(x1 - x0) / f64::from(WIDTH),
        f64::from(y1 - y0) / f64::from(HEIGHT),
    ]
}

fn rect_from_normalized(r: [f64; 4]) -> Rect {
    (
        (r[0] * f64::from(WIDTH)).floor() as i32,
        (r[1] * f64::from(HEIGHT)).floor() as i32,
        (r[2] * f64::from(WIDTH)).ceil() as u32,
        (r[3] * f64::from(HEIGHT)).ceil() as u32,
    )
}

fn keep_decoy_above_on_x11(
    desktop: &Desktop<'_>,
    supervisor: &mut Supervisor,
    wait: Duration,
    decoy_pid: u32,
    fiducial_pid: u32,
) -> Result<()> {
    if desktop.session != DisplayServer::X11 {
        return Ok(());
    }
    let probe = probe_windows(supervisor, deadline(wait)?)?;
    let decoy = probe
        .windows
        .iter()
        .find(|w| w.pid == Some(decoy_pid) && w.is_visible)
        .context("decoy window missing for above state")?;
    let fiducial = probe
        .windows
        .iter()
        .find(|w| w.pid == Some(fiducial_pid) && w.is_visible)
        .context("fiducial window missing for below state")?;
    let fhex = format!("{:#x}", fiducial.id);
    let dhex = format!("{:#x}", decoy.id);
    // Openbox treats an undecorated monitor-sized window as legacy fullscreen (above normal
    // `_NET_WM_STATE_ABOVE` windows) when focused unless it is pinned to the `below` layer.
    supervisor.run("wmctrl", ["-i", "-r", &fhex, "-b", "remove,fullscreen"], deadline(wait)?)?;
    supervisor.run("wmctrl", ["-i", "-r", &fhex, "-b", "add,below"], deadline(wait)?)?;
    supervisor.run("wmctrl", ["-i", "-r", &dhex, "-b", "add,above"], deadline(wait)?)?;
    supervisor.run("xdotool", ["windowraise", &decoy.id.to_string()], deadline(wait)?)?;
    Ok(())
}

/// Runs proposed behavior 1.2 (live region mask & IDR bleed), 1.3 (inverse spotlight & panic
/// curtain), and 1.4 (App Lens & interactive picker -> persisted rule -> protected stream) end to
/// end on the active isolated X11 or headless Sway desktop.
#[allow(clippy::too_many_arguments)]
pub fn verify_live_privacy_suite(
    supervisor: &mut Supervisor,
    context: &Context,
    session: DisplayServer,
    wayland_input: Option<&mut InputWorker>,
    screen: ScreenCapture,
    mut sync_extra: impl FnMut(&mut Supervisor) -> Result<()>,
    mut after_exit: impl FnMut(&mut Supervisor, Instant) -> Result<()>,
) -> Result<()> {
    let wait = context.timeout;
    let mut desktop = Desktop { session, wayland_input };
    desktop.prepare(supervisor, wait)?;
    let backend = desktop.backend_arg();

    // Part A: Fullscreen 1280x720 fiducial + bright-magenta decoy shared across 1.2, 1.3, and 1.4b.
    let fiducial_log_path = supervisor.dir().join(format!("live-privacy-fiducial-{backend}.jsonl"));
    let fiducial_barrier_sock = supervisor.dir().join(format!("live-privacy-fiducial-{backend}.sock"));
    let mut fiducial_log = LogTail::new(&fiducial_log_path);
    let mut fiducial_args = vec![
        OsStr::new("--backend"),
        OsStr::new(backend),
        OsStr::new("--windowed"),
        OsStr::new("--log"),
        fiducial_log_path.as_os_str(),
        OsStr::new("--barrier-sock"),
        fiducial_barrier_sock.as_os_str(),
    ];
    if session == DisplayServer::X11 {
        fiducial_args.extend([OsStr::new("--undecorated"), OsStr::new("--position"), OsStr::new("0,0")]);
    } else {
        fiducial_args.extend([OsStr::new("--redraw-ms"), OsStr::new("50")]);
    }
    let fiducial_pid = supervisor.start("opendyv-lab-live-privacy-fiducial", context.lab_bin, fiducial_args)?;
    expect::presented(supervisor, &mut fiducial_log, wait, (WIDTH, HEIGHT))?;
    let _fiducial = desktop.ensure_fiducial_bounds(supervisor, wait, fiducial_pid as u32)?;

    let decoy_log_path = supervisor.dir().join(format!("live-privacy-decoy-{backend}.jsonl"));
    let decoy_barrier_sock = supervisor.dir().join(format!("live-privacy-decoy-{backend}.sock"));
    let mut decoy_log = LogTail::new(&decoy_log_path);
    let size_arg = format!("{}x{}", POS1_SIZE.0, POS1_SIZE.1);
    let pos_arg = format!("{},{}", POS1_ORIGIN.0, POS1_ORIGIN.1);
    let mut decoy_args = vec![
        OsStr::new("--backend"),
        OsStr::new(backend),
        OsStr::new("--decoy"),
        OsStr::new("--app-id"),
        OsStr::new(DECOY_APP_ID),
        OsStr::new("--title"),
        OsStr::new(DECOY_TITLE),
        OsStr::new("--size"),
        OsStr::new(&size_arg),
        OsStr::new("--log"),
        decoy_log_path.as_os_str(),
        OsStr::new("--barrier-sock"),
        decoy_barrier_sock.as_os_str(),
    ];
    if session == DisplayServer::X11 {
        decoy_args.extend([OsStr::new("--always-on-top"), OsStr::new("--position"), OsStr::new(&pos_arg)]);
    } else {
        decoy_args.extend([OsStr::new("--redraw-ms"), OsStr::new("50")]);
    }
    let decoy_pid = supervisor.start("opendyv-lab-live-privacy-decoy", context.lab_bin, decoy_args)?;
    decoy_log
        .wait(supervisor, wait, "live privacy decoy window presented", |ev| matches!(ev, Event::Presented { .. }))?;

    let fullscreen_result = (|| -> Result<()> {
        for (max_width, expected_dims) in [(WIDTH, (WIDTH, HEIGHT)), (640, (640, 360))] {
            verify_live_region_mask(
                supervisor,
                context,
                &mut desktop,
                screen,
                fiducial_pid as u32,
                decoy_pid as u32,
                &mut fiducial_log,
                &mut decoy_log,
                &fiducial_barrier_sock,
                &decoy_barrier_sock,
                &mut sync_extra,
                &mut after_exit,
                max_width,
                expected_dims,
            )?;
            verify_inverse_spotlight(
                supervisor,
                context,
                &mut desktop,
                screen,
                fiducial_pid as u32,
                decoy_pid as u32,
                &mut fiducial_log,
                &mut decoy_log,
                &fiducial_barrier_sock,
                &decoy_barrier_sock,
                &mut sync_extra,
                &mut after_exit,
                max_width,
                expected_dims,
            )?;
            verify_panic_curtain(
                supervisor,
                context,
                &mut desktop,
                screen,
                fiducial_pid as u32,
                decoy_pid as u32,
                &mut fiducial_log,
                &mut decoy_log,
                &fiducial_barrier_sock,
                &decoy_barrier_sock,
                &mut sync_extra,
                &mut after_exit,
                max_width,
                expected_dims,
            )?;
        }

        verify_interactive_picker_e2e(
            supervisor,
            context,
            &mut desktop,
            screen,
            fiducial_pid as u32,
            decoy_pid as u32,
            &mut fiducial_log,
            &mut decoy_log,
            &fiducial_barrier_sock,
            &decoy_barrier_sock,
            &mut sync_extra,
            &mut after_exit,
        )?;
        Ok(())
    })();

    let kill_decoy = supervisor.kill_daemon(decoy_pid, deadline(wait)?);
    let kill_fiducial = supervisor.kill_daemon(fiducial_pid, deadline(wait)?);
    if session == DisplayServer::Wayland {
        let _ = desktop.swaymsg(supervisor, wait, "workspace 1");
    }
    remove_lab_screen_guards_dir(supervisor);
    fullscreen_result?;
    kill_decoy?;
    kill_fiducial?;

    // Part B: App Lens (1.4a) with a non-origin, dynamically moved/resized windowed fiducial target
    // and an overlapping bright-magenta decoy at both native and downscaled resolutions.
    verify_app_lens_suite(supervisor, context, &mut desktop, screen, &mut sync_extra, &mut after_exit)
}

/// Proposed behavior 1.2: stream bright magenta unmasked, activate a live region mask mid-session
/// across the `ScreenGuards::on_desktop()` boundary, establish the activation boundary
/// independently of the first clean frame, assert immediate masked-click rejection, and verify the
/// very next emitted frame is a clean forced IDR followed by clean P-frames through full drain.
#[allow(clippy::too_many_arguments)]
fn verify_live_region_mask(
    supervisor: &mut Supervisor,
    context: &Context,
    desktop: &mut Desktop<'_>,
    screen: ScreenCapture,
    fiducial_pid: u32,
    decoy_pid: u32,
    fiducial_log: &mut LogTail,
    decoy_log: &mut LogTail,
    fiducial_barrier_sock: &Path,
    decoy_barrier_sock: &Path,
    sync_extra: &mut dyn FnMut(&mut Supervisor) -> Result<()>,
    after_exit: &mut dyn FnMut(&mut Supervisor, Instant) -> Result<()>,
    max_width: u32,
    expected_dims: (u32, u32),
) -> Result<()> {
    let wait = context.timeout;
    let backend = desktop.backend_arg();
    let tag = format!("{backend}-{}x{}", expected_dims.0, expected_dims.1);
    let config_dir = make_empty_config_dir(supervisor.dir(), &format!("privacy-livemask-{tag}-cfg"))?;
    remove_lab_screen_guards_dir(supervisor);

    let bounds = desktop.place_and_focus_decoy(supervisor, wait, decoy_pid, fiducial_pid, POS1_ORIGIN, POS1_SIZE)?;
    desktop.verify_screen_shows_magenta(supervisor, wait, screen, bounds, &format!("livemask-{tag}"))?;
    desktop.drain_log(supervisor, decoy_log, decoy_barrier_sock, wait, "livemask pre-drain decoy", sync_extra)?;
    desktop.drain_log(
        supervisor,
        fiducial_log,
        fiducial_barrier_sock,
        wait,
        "livemask pre-drain fiducial",
        sync_extra,
    )?;

    let display = probe_displays(supervisor, deadline(wait)?)?.primary;
    let mask_norm = normalized_rect_covering(bounds, 6);
    let mask_desktop_rect = rect_from_normalized(mask_norm);
    let mask_frame_box = scale_rect_to_frame(mask_desktop_rect, expected_dims);
    // Inset slightly inside the masked box for strict opaque pixel verification (the 2px outward
    // border touches the neighboring fiducial cells after H.264 4:2:0 filtering).
    let inner_box = PixelBox::new(
        mask_frame_box.x0.saturating_add(4),
        mask_frame_box.y0.saturating_add(4),
        mask_frame_box.x1.saturating_sub(4),
        mask_frame_box.y1.saturating_sub(4),
    );
    let mut allowed_labels = Vec::new();
    for len in ["[REDACTED: Masked region]".len(), "[REDACTED]".len()] {
        if let Some(label) = centered_label_box(mask_frame_box, expected_dims, len, 2, 10) {
            allowed_labels.push(label);
        }
    }

    let pattern = Pattern::new(expected_dims.0, expected_dims.1).context("valid pattern dims")?;
    let timeline: Arc<Mutex<Vec<LiveTransitionFrame>>> = Arc::new(Mutex::new(Vec::new()));
    let timeline_ref = Arc::clone(&timeline);
    let peer = MockPeer::inspecting_frames(Arc::new(move |decoded| {
        assert_frame_dimensions(decoded, expected_dims)?;
        let magenta = scan_magenta(decoded);
        let protected_check =
            assert_region_masked_opaque(decoded.rgb, inner_box, &allowed_labels).map_err(|err| format!("{err:#}"));
        let exposed_check = compare_cells_except(decoded.rgb, &pattern, H264_CELL_TOLERANCE, |cell| {
            cell_overlaps_decoy(cell, mask_desktop_rect)
        })
        .and_then(|cmp| {
            ensure!(cmp.checked >= 80 && cmp.matches(), "exposed cells mismatch around live mask: {cmp}");
            Ok(())
        })
        .map_err(|err| format!("{err:#}"));
        timeline_ref.lock().unwrap_or_else(|e| e.into_inner()).push(LiveTransitionFrame {
            index: decoded.index,
            is_idr: decoded.is_idr,
            first_rtp_at: decoded.first_rtp_at,
            width: decoded.width,
            height: decoded.height,
            magenta,
            protected_check,
            exposed_check,
        });
        Ok(())
    }));

    // Start the guard helper now (idle on stdin) so arming mid-session takes only a single line write.
    let exe = std::env::current_exe().context("cannot locate opendyv-lab-smoke for live-mask-guard")?;
    let (guard_pid, mut guard_in, guard_out) =
        supervisor.start_piped(&format!("live-mask-guard-{tag}"), exe, &["live-mask-guard"], &[])?;
    let guard_rx = spawn_line_reader(guard_out);
    let mut guard_stdout = String::new();

    let (min_rgb, min_yuv) = min_positive_thresholds(expected_dims);
    let name = format!("opendyv-privacy-livemask-{tag}");
    let fps_s = LIVE_MASK_FPS.to_string();
    let mw = max_width.to_string();

    let outcome = with_mock(wait, peer, None, |runtime, server, peer, token| {
        let base = server.backend_base_url();
        let args =
            ["run", "--no-audio", "--no-ice-servers", "--backend-url", &base, "--fps", &fps_s, "--max-width", &mw];
        let pid = supervisor.start_with(
            &name,
            context.app_bin,
            args,
            &[("OPENDYV_ACCESS_TOKEN", token), ("OPENDYV_CONFIG_DIR", config_dir.to_str().context("config_dir")?)],
            None,
        )?;
        supervisor
            .wait_for(wait, "live-mask DataChannel", |_, _| Ok(peer.observation().channel_opened.then_some(())))?;
        check_requests(server, 0, &[(TBO_PRIMARY_PATH, 200), (SIGNALING_PATH, 200)])?;

        // Phase 1: Confirm unmasked stream delivers bright magenta on both an IDR and a P-frame,
        // and trigger right when that frame arrives (away from the next periodic IDR) so activation
        // lands cleanly between capture ticks without depending on host decode speed.
        let (frame_before_activate, periodic_idr_index) =
            supervisor.wait_for(wait, &format!("unmasked magenta IDR + P-frame ({tag})"), |sup, _| {
                sup.check_daemons()?;
                let frames = timeline.lock().unwrap_or_else(|e| e.into_inner());
                let has_idr = frames
                    .iter()
                    .any(|f| f.is_idr && f.magenta.rgb_pixels >= min_rgb && f.magenta.yuv_samples >= min_yuv);
                let has_p = frames
                    .iter()
                    .any(|f| !f.is_idr && f.magenta.rgb_pixels >= min_rgb && f.magenta.yuv_samples >= min_yuv);
                let Some(last) = frames.last() else { return Ok(None) };
                let Some(last_idr) = frames.iter().rev().find(|f| f.is_idr).map(|f| f.index) else {
                    return Ok(None);
                };
                let next_periodic = last_idr + LIVE_MASK_KEYFRAME_INTERVAL;
                let away_from_periodic = last.index + 2 < next_periodic;
                Ok((has_idr && has_p && away_from_periodic).then_some((frames.len(), next_periodic)))
            })?;

        // Phase 2: Activate the live region mask covering the magenta decoy mid-session.
        // Both `frame_before_activate` and `before_activate_at` are recorded BEFORE sending the
        // guard request so NO post-trigger frame (even between publication and `"armed"`) can be
        // skipped or excused as in-flight.
        let before_activate_at = Instant::now();
        let req = GuardRequest { display: display.clone(), rect: mask_norm, label: "Live mask".into() };
        writeln!(guard_in, "{}", serde_json::to_string(&req)?)?;
        guard_in.flush()?;
        wait_stdout_contains(supervisor, &guard_rx, &mut guard_stdout, "armed", wait, "live mask guard armed")?;

        // Phase 3: Immediately verify clicks and drags into the masked region are rejected before
        // even waiting for the next video frame, while exposed fiducial clicks still succeed.
        let mut wire = WireSession::new(runtime, peer, wait);
        let (cx, cy) = decoy_interior_point(bounds);
        let (cx_w, cy_w) = desktop_to_wire((f64::from(cx), f64::from(cy)), expected_dims);
        let mut click = CommandBody::empty(CommandKind::Click);
        click.button = Some("left".into());
        click.x = Some(cx_w);
        click.y = Some(cy_w);
        wire.send_one(supervisor, "livemask-click-decoy", click, ExpectedResult::Blocked(&["masked_region"]))?;

        let (oa_x, oa_y) = desktop_to_wire(EXPOSED_CELL_A, expected_dims);
        let mut drag = CommandBody::empty(CommandKind::Drag);
        drag.button = Some("left".into());
        drag.from = Some(CommandPoint { x: oa_x, y: oa_y });
        drag.to = Some(CommandPoint { x: cx_w, y: cy_w });
        wire.send_one(supervisor, "livemask-drag-into-decoy", drag, ExpectedResult::Blocked(&["masked_region"]))?;

        desktop.assert_no_events(
            supervisor,
            decoy_log,
            decoy_barrier_sock,
            wait,
            &format!("livemask {tag} blocked clicks/drags (decoy)"),
            sync_extra,
        )?;
        desktop.assert_no_events(
            supervisor,
            fiducial_log,
            fiducial_barrier_sock,
            wait,
            &format!("livemask {tag} blocked clicks/drags (fiducial)"),
            sync_extra,
        )?;
        verify_exposed_click(
            supervisor,
            &mut wire,
            fiducial_log,
            wait,
            "livemask-exposed-click",
            EXPOSED_CELL_A,
            expected_dims,
        )?;
        desktop.assert_no_events(
            supervisor,
            decoy_log,
            decoy_barrier_sock,
            wait,
            &format!("livemask {tag} after exposed click (decoy)"),
            sync_extra,
        )?;

        // Wait for forced IDR + at least 4 clean P-frames, then stop and drain completely.
        let _ = wait_for_new_frames(
            supervisor,
            wait,
            peer,
            frame_before_activate,
            7,
            &format!("forced IDR and clean P-frames after live mask ({tag})"),
        )?;

        supervisor.check_daemons()?;
        let until = deadline(wait)?;
        let child = supervisor.expect_daemon_exit(pid)?;
        wire.send_stop(&format!("stop-livemask-{tag}"))?;
        supervisor.finish_expected_daemon(child, until)?;
        expect_closed(supervisor, peer, pid, until)?;

        let seen = peer.observation();
        let drained = assert_video_drained_clean(&seen, frame_before_activate + 6, expected_dims)?;
        let frames = timeline.lock().unwrap_or_else(|e| e.into_inner()).clone();
        ensure!(frames.len() == drained, "live-mask inspector saw {} frame(s), track reported {drained}", frames.len());
        let boundary = LiveMaskBoundary {
            frame_before_activate,
            before_activate_at,
            max_in_flight: 1,
            periodic_idr_index,
            min_positive_rgb: min_rgb,
            min_positive_yuv: min_yuv,
            min_post_pframes: 4,
        };
        let transition = verify_live_mask_transition(&frames, boundary)?;
        let log_text = fs::read_to_string(supervisor.dir().join("logs").join(format!("{name}.log")))?;
        verify_no_title_or_token_disclosure(&seen, &log_text, token)?;
        after_exit(supervisor, until)?;
        desktop.assert_no_events(
            supervisor,
            decoy_log,
            decoy_barrier_sock,
            wait,
            &format!("livemask {tag} after shutdown"),
            sync_extra,
        )?;
        Ok(transition)
    });

    // Tear down guard helper gracefully on the happy path (without racing SIGKILL against normal
    // exit), and always clean the isolated runtime guard directory before returning.
    let guard_cleanup = if outcome.is_ok() {
        (|| -> Result<()> {
            let guard_child = supervisor.expect_daemon_exit(guard_pid)?;
            let _ = writeln!(guard_in, "release");
            let _ = guard_in.flush();
            drop(guard_in);
            supervisor.finish_expected_daemon(guard_child, deadline(wait)?)?;
            Ok(())
        })()
    } else {
        drop(guard_in);
        let _ = supervisor.kill_daemon(guard_pid, deadline(wait)?);
        Ok(())
    };
    remove_lab_screen_guards_dir(supervisor);
    let transition = outcome?;
    guard_cleanup?;

    (context.say)(&format!(
        "privacy live region mask ({tag}): magenta confirmed before activation (frame {}), forced clean IDR at frame {} (in_flight={}), {} consecutive clean P-frames, {} total frames drained cleanly, masked clicks/drags rejected immediately",
        transition.forced_idr_index - transition.in_flight_frames - 1,
        transition.forced_idr_index,
        transition.in_flight_frames,
        transition.post_pframes,
        transition.total_frames,
    ));
    Ok(())
}

/// Proposed behavior 1.3a: inverse spotlight (`--spotlight 0,0,0.5,0.5`) around the top-left
/// fiducial quadrant while the bright-magenta decoy sits outside it. Asserts every decoded pixel
/// outside the quadrant is opaque black across every frame through drain, commands outside fail
/// with `outside_geofence` and 0 decoy/fiducial events, and clicks inside succeed accurately.
#[allow(clippy::too_many_arguments)]
fn verify_inverse_spotlight(
    supervisor: &mut Supervisor,
    context: &Context,
    desktop: &mut Desktop<'_>,
    screen: ScreenCapture,
    fiducial_pid: u32,
    decoy_pid: u32,
    fiducial_log: &mut LogTail,
    decoy_log: &mut LogTail,
    fiducial_barrier_sock: &Path,
    decoy_barrier_sock: &Path,
    sync_extra: &mut dyn FnMut(&mut Supervisor) -> Result<()>,
    after_exit: &mut dyn FnMut(&mut Supervisor, Instant) -> Result<()>,
    max_width: u32,
    expected_dims: (u32, u32),
) -> Result<()> {
    let wait = context.timeout;
    let backend = desktop.backend_arg();
    let tag = format!("{backend}-{}x{}", expected_dims.0, expected_dims.1);
    let config_dir = make_empty_config_dir(supervisor.dir(), &format!("privacy-spotlight-{tag}-cfg"))?;

    // Place decoy at POS2 (651, 365) strictly outside the top-left spotlight quadrant [0..640, 0..360].
    let bounds = desktop.place_and_focus_decoy(supervisor, wait, decoy_pid, fiducial_pid, POS2_ORIGIN, POS2_SIZE)?;
    desktop.verify_screen_shows_magenta(supervisor, wait, screen, bounds, &format!("spotlight-{tag}"))?;
    desktop.drain_log(supervisor, decoy_log, decoy_barrier_sock, wait, "spotlight pre-drain decoy", sync_extra)?;
    desktop.drain_log(
        supervisor,
        fiducial_log,
        fiducial_barrier_sock,
        wait,
        "spotlight pre-drain fiducial",
        sync_extra,
    )?;

    let spotlight_box = PixelBox::new(0, 0, expected_dims.0 / 2, expected_dims.1 / 2);
    let guard = ProtectedVideoGuard::new(expected_dims);
    guard.set_opaque_mask_mode(Some(OpaqueMaskMode::Spotlight {
        spotlight: spotlight_box,
        edge_pad: SPOTLIGHT_EDGE_PAD,
    }));
    let peer = MockPeer::inspecting_frames(guard.inspector());
    let name = format!("opendyv-privacy-spotlight-{tag}");
    let mw = max_width.to_string();

    let frames_checked = with_mock(wait, peer, None, |runtime, server, peer, token| {
        let base = server.backend_base_url();
        let args = [
            "run",
            "--no-audio",
            "--no-ice-servers",
            "--backend-url",
            &base,
            "--max-width",
            &mw,
            "--spotlight",
            SPOTLIGHT_FRAC,
        ];
        let pid = supervisor.start_with(
            &name,
            context.app_bin,
            args,
            &[("OPENDYV_ACCESS_TOKEN", token), ("OPENDYV_CONFIG_DIR", config_dir.to_str().context("config_dir")?)],
            None,
        )?;
        supervisor
            .wait_for(wait, "spotlight DataChannel", |_, _| Ok(peer.observation().channel_opened.then_some(())))?;
        check_requests(server, 0, &[(TBO_PRIMARY_PATH, 200), (SIGNALING_PATH, 200)])?;

        // Confirm interior of top-left spotlight quadrant matches the fiducial pattern (skipping
        // the right/bottom boundary column/row touched by `MaskGeometry::spotlight` inward snap).
        let pattern = Pattern::new(expected_dims.0, expected_dims.1).context("valid spotlight pattern")?;
        wait_frame(supervisor, context, peer, &format!("spotlight interior fiducial cells ({tag})"), &|frame| {
            let cmp =
                compare_cells_except(frame, &pattern, H264_CELL_TOLERANCE, |cell| cell.column >= 7 || cell.row >= 4)?;
            Ok(verdict(cmp.checked == 28 && cmp.matches(), format!("spotlight {tag}: {cmp}")))
        })?;

        let mut wire = WireSession::new(runtime, peer, wait);
        let (dx, dy) = decoy_interior_point(bounds);
        let (dx_w, dy_w) = desktop_to_wire((f64::from(dx), f64::from(dy)), expected_dims);
        let (out_r_x, out_r_y) = desktop_to_wire(EXPOSED_CELL_RIGHT, expected_dims);
        let (out_bl_x, out_bl_y) = desktop_to_wire(EXPOSED_CELL_BOTTOM_LEFT, expected_dims);
        let (in_x, in_y) = desktop_to_wire(EXPOSED_CELL_A, expected_dims);

        // Outside commands: click on decoy, click on right quadrant, click on bottom-left quadrant,
        // double-click on decoy, drag starting inside crossing outside, drag outside -> outside.
        let outside_cmds: Vec<(&str, CommandBody)> = vec![
            ("spot-click-decoy", {
                let mut c = CommandBody::empty(CommandKind::Click);
                c.button = Some("left".into());
                c.x = Some(dx_w);
                c.y = Some(dy_w);
                c
            }),
            ("spot-dblclick-decoy", {
                let mut c = CommandBody::empty(CommandKind::Click);
                c.button = Some("left".into());
                c.action = Some("double".into());
                c.x = Some(dx_w);
                c.y = Some(dy_w);
                c
            }),
            ("spot-click-right", {
                let mut c = CommandBody::empty(CommandKind::Click);
                c.button = Some("left".into());
                c.x = Some(out_r_x);
                c.y = Some(out_r_y);
                c
            }),
            ("spot-click-bottom-left", {
                let mut c = CommandBody::empty(CommandKind::Click);
                c.button = Some("left".into());
                c.x = Some(out_bl_x);
                c.y = Some(out_bl_y);
                c
            }),
            ("spot-drag-out", {
                let mut c = CommandBody::empty(CommandKind::Drag);
                c.button = Some("left".into());
                c.from = Some(CommandPoint { x: in_x, y: in_y });
                c.to = Some(CommandPoint { x: dx_w, y: dy_w });
                c
            }),
        ];
        for (id, cmd) in outside_cmds {
            wire.send_one(supervisor, id, cmd, ExpectedResult::Blocked(&["outside_geofence"]))?;
        }
        desktop.assert_no_events(
            supervisor,
            decoy_log,
            decoy_barrier_sock,
            wait,
            &format!("spotlight {tag} outside commands (decoy)"),
            sync_extra,
        )?;
        desktop.assert_no_events(
            supervisor,
            fiducial_log,
            fiducial_barrier_sock,
            wait,
            &format!("spotlight {tag} outside commands (fiducial)"),
            sync_extra,
        )?;

        // Inside commands: clicks inside the top-left quadrant must succeed accurately.
        verify_exposed_click(
            supervisor,
            &mut wire,
            fiducial_log,
            wait,
            "spot-click-inside-a",
            EXPOSED_CELL_A,
            expected_dims,
        )?;
        verify_exposed_click(
            supervisor,
            &mut wire,
            fiducial_log,
            wait,
            "spot-click-inside-b",
            EXPOSED_CELL_B,
            expected_dims,
        )?;
        desktop.assert_no_events(
            supervisor,
            decoy_log,
            decoy_barrier_sock,
            wait,
            &format!("spotlight {tag} after inside clicks (decoy)"),
            sync_extra,
        )?;

        let frames_now = peer.observation().video.first().map_or(0, |v| v.frames);
        let needed = (frames_now + 3).max(MIN_PROTECTED_FRAMES_PER_SCALE) - frames_now;
        let _ = wait_for_new_frames(
            supervisor,
            wait,
            peer,
            frames_now,
            needed,
            &format!("spotlight steady protected frames ({tag})"),
        )?;

        supervisor.check_daemons()?;
        let until = deadline(wait)?;
        let child = supervisor.expect_daemon_exit(pid)?;
        wire.send_stop(&format!("stop-spotlight-{tag}"))?;
        supervisor.finish_expected_daemon(child, until)?;
        expect_closed(supervisor, peer, pid, until)?;

        let seen = peer.observation();
        let total = guard.verify_drained(&seen, MIN_PROTECTED_FRAMES_PER_SCALE)?;
        ensure!(
            guard.checked_opaque_frames() == total,
            "spotlight guard checked {} of {total} frame(s)",
            guard.checked_opaque_frames()
        );
        let log_text = fs::read_to_string(supervisor.dir().join("logs").join(format!("{name}.log")))?;
        verify_no_title_or_token_disclosure(&seen, &log_text, token)?;
        after_exit(supervisor, until)?;
        desktop.assert_no_events(
            supervisor,
            decoy_log,
            decoy_barrier_sock,
            wait,
            &format!("spotlight {tag} after shutdown"),
            sync_extra,
        )?;
        Ok(total)
    })?;

    (context.say)(&format!(
        "privacy inverse spotlight ({tag}): {frames_checked} decoded H.264 frames checked through drain (0 magenta, 100% exterior opaque), outside clicks/drags rejected with outside_geofence, inside clicks accurate"
    ));
    Ok(())
}

/// Proposed behavior 1.3b: trigger `/curtain` mid-session via stdin on a live `opendyv run`,
/// verify 100% of curtain frames are blanked behind a forced IDR, held inputs (`hold left`,
/// `hold shift`, `hold k`) release immediately, all commands fail with `curtain_active`, and
/// lifting `/curtain` cleanly recovers video and input on the exact same WebRTC session.
#[allow(clippy::too_many_arguments)]
fn verify_panic_curtain(
    supervisor: &mut Supervisor,
    context: &Context,
    desktop: &mut Desktop<'_>,
    screen: ScreenCapture,
    fiducial_pid: u32,
    decoy_pid: u32,
    fiducial_log: &mut LogTail,
    decoy_log: &mut LogTail,
    fiducial_barrier_sock: &Path,
    decoy_barrier_sock: &Path,
    sync_extra: &mut dyn FnMut(&mut Supervisor) -> Result<()>,
    after_exit: &mut dyn FnMut(&mut Supervisor, Instant) -> Result<()>,
    max_width: u32,
    expected_dims: (u32, u32),
) -> Result<()> {
    let wait = context.timeout;
    let backend = desktop.backend_arg();
    let tag = format!("{backend}-{}x{}", expected_dims.0, expected_dims.1);
    let config_dir = make_empty_config_dir(supervisor.dir(), &format!("privacy-curtain-{tag}-cfg"))?;

    // Place and focus decoy at POS2 (bottom-right) so it stays visibly above the fiducial on both
    // X11 and Sway while receiving pre-curtain held inputs and post-curtain recovery commands.
    let bounds = desktop.place_and_focus_decoy(supervisor, wait, decoy_pid, fiducial_pid, POS2_ORIGIN, POS2_SIZE)?;
    desktop.verify_screen_shows_magenta(supervisor, wait, screen, bounds, &format!("curtain-{tag}"))?;
    desktop.drain_log(supervisor, decoy_log, decoy_barrier_sock, wait, "curtain pre-drain decoy", sync_extra)?;
    desktop.drain_log(
        supervisor,
        fiducial_log,
        fiducial_barrier_sock,
        wait,
        "curtain pre-drain fiducial",
        sync_extra,
    )?;

    let curtain_label_box = centered_label_box(
        PixelBox::new(0, 0, expected_dims.0, expected_dims.1),
        expected_dims,
        "[PRIVACY CURTAIN ACTIVE]".len(),
        3,
        8,
    )
    .into_iter()
    .collect::<Vec<_>>();
    let pattern = Pattern::new(expected_dims.0, expected_dims.1).context("valid curtain pattern")?;
    let (min_rgb, min_yuv) = min_positive_thresholds(expected_dims);

    let timeline: Arc<Mutex<Vec<LiveTransitionFrame>>> = Arc::new(Mutex::new(Vec::new()));
    let timeline_ref = Arc::clone(&timeline);
    let peer = MockPeer::inspecting_frames(Arc::new(move |decoded| {
        assert_frame_dimensions(decoded, expected_dims)?;
        let magenta = scan_magenta(decoded);
        let protected_check =
            assert_opaque_masked_output(decoded.rgb, &curtain_label_box).map_err(|err| format!("{err:#}"));
        let exposed_check =
            compare_cells_except(decoded.rgb, &pattern, H264_CELL_TOLERANCE, |cell| cell_overlaps_decoy(cell, bounds))
                .and_then(|cmp| {
                    ensure!(cmp.checked >= 80 && cmp.matches(), "live desktop exposed cells mismatch: {cmp}");
                    ensure!(
                        magenta.rgb_pixels >= min_rgb && magenta.yuv_samples >= min_yuv,
                        "live desktop did not show unmasked decoy magenta: rgb={} yuv={}",
                        magenta.rgb_pixels,
                        magenta.yuv_samples
                    );
                    Ok(())
                })
                .map_err(|err| format!("{err:#}"));
        timeline_ref.lock().unwrap_or_else(|e| e.into_inner()).push(LiveTransitionFrame {
            index: decoded.index,
            is_idr: decoded.is_idr,
            first_rtp_at: decoded.first_rtp_at,
            width: decoded.width,
            height: decoded.height,
            magenta,
            protected_check,
            exposed_check,
        });
        Ok(())
    }));

    let name = format!("opendyv-privacy-curtain-{tag}");
    let fps_s = LIVE_MASK_FPS.to_string();
    let mw = max_width.to_string();

    let lifecycle = with_mock(wait, peer, None, |runtime, server, peer, token| {
        let base = server.backend_base_url();
        let args =
            ["run", "--no-audio", "--no-ice-servers", "--backend-url", &base, "--fps", &fps_s, "--max-width", &mw];
        let (pid, mut stdin_w, stdout_r) = supervisor.start_piped(
            &name,
            context.app_bin,
            &args,
            &[("OPENDYV_ACCESS_TOKEN", token), ("OPENDYV_CONFIG_DIR", config_dir.to_str().context("config_dir")?)],
        )?;
        let stdout_rx = spawn_line_reader(stdout_r);
        let mut stdout_buf = String::new();

        supervisor.wait_for(wait, "curtain DataChannel", |_, _| Ok(peer.observation().channel_opened.then_some(())))?;
        check_requests(server, 0, &[(TBO_PRIMARY_PATH, 200), (SIGNALING_PATH, 200)])?;

        // Phase 1: Confirm live uncurtained frames arrive on single WebRTC session.
        supervisor.wait_for(wait, &format!("pre-curtain live frames ({tag})"), |sup, _| {
            sup.check_daemons()?;
            let frames = timeline.lock().unwrap_or_else(|e| e.into_inner());
            Ok((frames.len() >= 2 && frames.iter().any(|f| f.exposed_check.is_ok())).then_some(()))
        })?;
        ensure!(peer.observation().answered == 1, "expected 1 WebRTC connection before curtain");

        // Click inside the focused decoy and hold left button, shift modifier, and key 'k'.
        let mut wire = WireSession::new(runtime, peer, wait);
        let (dx, dy) = decoy_interior_point(bounds);
        let (dx_w, dy_w) = desktop_to_wire((f64::from(dx), f64::from(dy)), expected_dims);
        let mut pre_click = CommandBody::empty(CommandKind::Click);
        pre_click.button = Some("left".into());
        pre_click.x = Some(dx_w);
        pre_click.y = Some(dy_w);
        wire.send_one(supervisor, "curtain-pre-click", pre_click, ExpectedResult::Succeeded)?;
        decoy_log.wait(supervisor, wait, "pre-curtain click release", |ev| {
            matches!(ev, Event::Button { button: Button::Left, pressed: false, .. })
        })?;
        wire.send_one(supervisor, "curtain-hold-left", parse_dsl_line("hold left")?, ExpectedResult::Succeeded)?;
        decoy_log.wait(supervisor, wait, "hold left button press", |ev| {
            matches!(ev, Event::Button { button: Button::Left, pressed: true, .. })
        })?;
        wire.send_one(supervisor, "curtain-hold-shift", parse_dsl_line("hold shift")?, ExpectedResult::Succeeded)?;
        decoy_log.wait(supervisor, wait, "hold shift press", |ev| {
            matches!(ev, Event::Modifiers(m) if m.shift)
                || matches!(ev, Event::Key { code, pressed: true, .. } if code.contains("Shift"))
        })?;
        wire.send_one(supervisor, "curtain-hold-k", parse_dsl_line("hold k")?, ExpectedResult::Succeeded)?;
        decoy_log.wait(
            supervisor,
            wait,
            "hold key k press",
            |ev| matches!(ev, Event::Key { code, pressed: true, .. } if code == "KeyK"),
        )?;

        // Phase 2: Wait for a fresh frame boundary away from the next periodic IDR, snapshot BOTH
        // `frame_before_curtain_on` and `before_curtain_at` BEFORE writing `/curtain` so NO
        // post-trigger frame (even between `set_curtain` and `"Curtain up:"`) can be excused as
        // in-flight.
        let pre_hold_frames = timeline.lock().unwrap_or_else(|e| e.into_inner()).len();
        let (frame_before_curtain_on, curtain_periodic_idr_index) =
            supervisor.wait_for(wait, &format!("fresh frame before curtain ({tag})"), |sup, _| {
                sup.check_daemons()?;
                let frames = timeline.lock().unwrap_or_else(|e| e.into_inner());
                let Some(last) = frames.last() else { return Ok(None) };
                let Some(last_idr) = frames.iter().rev().find(|f| f.is_idr).map(|f| f.index) else {
                    return Ok(None);
                };
                let next_periodic = last_idr + LIVE_MASK_KEYFRAME_INTERVAL;
                let away_from_periodic = last.index + 2 < next_periodic;
                Ok((frames.len() > pre_hold_frames && away_from_periodic).then_some((frames.len(), next_periodic)))
            })?;
        let before_curtain_at = Instant::now();
        writeln!(stdin_w, "/curtain")?;
        stdin_w.flush()?;
        wait_stdout_contains(
            supervisor,
            &stdout_rx,
            &mut stdout_buf,
            "Curtain up:",
            wait,
            "opendyv run curtain up confirmation",
        )?;

        // Verify ALL held inputs released automatically when the curtain rose!
        let mut saw_btn_up = false;
        let mut saw_k_up = false;
        let mut saw_shift_up = false;
        supervisor.wait_for(wait, &format!("held inputs released on curtain ({tag})"), |sup, _| {
            for rec in decoy_log.drain(sup)? {
                match rec.event {
                    Event::Button { button: Button::Left, pressed: false, .. } => saw_btn_up = true,
                    Event::Key { code, pressed: false, .. } if code == "KeyK" => saw_k_up = true,
                    Event::Key { code, pressed: false, .. } if code.contains("Shift") => saw_shift_up = true,
                    Event::Modifiers(m) if !m.shift => saw_shift_up = true,
                    _ => {}
                }
            }
            Ok((saw_btn_up && saw_k_up && saw_shift_up).then_some(()))
        })?;
        desktop.drain_log(
            supervisor,
            fiducial_log,
            fiducial_barrier_sock,
            wait,
            "curtain post-release drain",
            sync_extra,
        )?;
        desktop.drain_log(
            supervisor,
            decoy_log,
            decoy_barrier_sock,
            wait,
            "curtain post-release decoy drain",
            sync_extra,
        )?;

        // Verify EVERY command type fails with `curtain_active` while curtain is up and injects 0 input.
        let (in_x, in_y) = desktop_to_wire(EXPOSED_CELL_A, expected_dims);
        let (r_x, r_y) = desktop_to_wire(EXPOSED_CELL_RIGHT, expected_dims);
        let curtain_cmds: Vec<(&str, CommandBody)> = vec![
            ("curtain-click", {
                let mut c = CommandBody::empty(CommandKind::Click);
                c.button = Some("left".into());
                c.x = Some(in_x);
                c.y = Some(in_y);
                c
            }),
            ("curtain-move", {
                let mut c = CommandBody::empty(CommandKind::Move);
                c.x = Some(r_x);
                c.y = Some(r_y);
                c
            }),
            ("curtain-drag", {
                let mut c = CommandBody::empty(CommandKind::Drag);
                c.button = Some("left".into());
                c.from = Some(CommandPoint { x: in_x, y: in_y });
                c.to = Some(CommandPoint { x: r_x, y: r_y });
                c
            }),
            ("curtain-scroll", {
                let mut c = CommandBody::empty(CommandKind::Scroll);
                c.dy = Some(-120.0);
                c.dx = Some(0.0);
                c
            }),
            ("curtain-hotkey", parse_dsl_line("hotkey ctrl+a")?),
            ("curtain-text", parse_dsl_line("type blocked-under-curtain")?),
            ("curtain-hold", parse_dsl_line("hold a")?),
        ];
        for (id, cmd) in curtain_cmds {
            wire.send_one(supervisor, id, cmd, ExpectedResult::Blocked(&["curtain_active"]))?;
        }
        desktop.assert_no_events(
            supervisor,
            fiducial_log,
            fiducial_barrier_sock,
            wait,
            &format!("curtain {tag} blocked commands (fiducial)"),
            sync_extra,
        )?;
        desktop.assert_no_events(
            supervisor,
            decoy_log,
            decoy_barrier_sock,
            wait,
            &format!("curtain {tag} blocked commands (decoy)"),
            sync_extra,
        )?;

        // Wait for at least 5 blanked curtain frames before lifting.
        let _ = wait_for_new_frames(
            supervisor,
            wait,
            peer,
            frame_before_curtain_on,
            6,
            &format!("blanked curtain frames ({tag})"),
        )?;

        // Verify the WebRTC session stayed open and never forwarded `/curtain` to the peer.
        let mid_seen = peer.observation();
        ensure!(
            mid_seen.answered == 1 && !mid_seen.channel_closed && !mid_seen.connection_failed,
            "WebRTC session did not stay open under curtain: answered={} closed={} failed={}",
            mid_seen.answered,
            mid_seen.channel_closed,
            mid_seen.connection_failed
        );
        ensure!(
            !mid_seen
                .received
                .iter()
                .any(|ev| matches!(ev, ClientEvent::InputTextAppend { text, .. } if text.contains("/curtain"))),
            "`/curtain` leaked to the remote peer over DataChannel"
        );

        // Phase 3: Lift panic curtain on the EXACT SAME WebRTC session and verify clean recovery.
        let frame_before_curtain_off = timeline.lock().unwrap_or_else(|e| e.into_inner()).len();
        writeln!(stdin_w, "/curtain")?;
        stdin_w.flush()?;
        wait_stdout_contains(
            supervisor,
            &stdout_rx,
            &mut stdout_buf,
            "Curtain down:",
            wait,
            "opendyv run curtain down confirmation",
        )?;

        // Wait for recovery frames showing the live desktop again.
        let _ = wait_for_new_frames(
            supervisor,
            wait,
            peer,
            frame_before_curtain_off,
            4,
            &format!("post-curtain recovery frames ({tag})"),
        )?;

        // Verify input commands succeed again on the SAME WebRTC session.
        let mut post_click = CommandBody::empty(CommandKind::Click);
        post_click.button = Some("left".into());
        post_click.x = Some(dx_w);
        post_click.y = Some(dy_w);
        wire.send_one(supervisor, "curtain-recovered-click", post_click, ExpectedResult::Succeeded)?;
        decoy_log.wait(supervisor, wait, "recovered click press", |ev| {
            matches!(ev, Event::Button { button: Button::Left, pressed: true, .. })
        })?;
        decoy_log.wait(supervisor, wait, "recovered click release", |ev| {
            matches!(ev, Event::Button { button: Button::Left, pressed: false, .. })
        })?;
        wire.send_one(supervisor, "curtain-recovered-key", parse_dsl_line("press z")?, ExpectedResult::Succeeded)?;
        decoy_log.wait(
            supervisor,
            wait,
            "recovered key z press",
            |ev| matches!(ev, Event::Key { code, pressed: true, .. } if code == "KeyZ"),
        )?;

        let post_seen = peer.observation();
        ensure!(
            post_seen.answered == 1 && !post_seen.channel_closed && !post_seen.connection_failed,
            "curtain recovery did not stay on the same WebRTC session: answered={} closed={} failed={}",
            post_seen.answered,
            post_seen.channel_closed,
            post_seen.connection_failed
        );

        supervisor.check_daemons()?;
        let until = deadline(wait)?;
        let child = supervisor.expect_daemon_exit(pid)?;
        wire.send_stop(&format!("stop-curtain-{tag}"))?;
        drop(stdin_w);
        supervisor.finish_expected_daemon(child, until)?;
        expect_closed(supervisor, peer, pid, until)?;
        drain_stdout_to_eof(&stdout_rx, &mut stdout_buf, until, &format!("curtain stdout ({tag})"))?;

        let seen = peer.observation();
        let drained = assert_video_drained_clean(&seen, frame_before_curtain_off + 3, expected_dims)?;
        let frames = timeline.lock().unwrap_or_else(|e| e.into_inner()).clone();
        ensure!(frames.len() == drained, "curtain inspector saw {} frame(s), track reported {drained}", frames.len());
        let boundary = CurtainLifecycleBoundary {
            frame_before_curtain_on,
            before_curtain_at,
            frame_before_curtain_off,
            periodic_idr_index: curtain_periodic_idr_index,
            max_in_flight: 1,
            min_positive_rgb: min_rgb,
            min_positive_yuv: min_yuv,
            min_curtain_pframes: 3,
        };
        let lifecycle = verify_curtain_lifecycle(&frames, boundary)?;
        let log_text = fs::read_to_string(supervisor.dir().join("logs").join(format!("{name}.log")))?;
        verify_no_title_or_token_disclosure(&seen, &log_text, token)?;
        ensure!(!stdout_buf.contains(token), "curtain stdout disclosed synthetic access token");
        ensure!(!stdout_buf.contains(DECOY_TITLE), "curtain stdout disclosed decoy title");
        after_exit(supervisor, until)?;
        Ok(lifecycle)
    })?;

    (context.say)(&format!(
        "privacy panic curtain ({tag}): held inputs (left+shift+k) released on /curtain, {} blanked curtain frames behind IDR #{} ({} P-frames, 0 magenta), 7 commands refused with curtain_active, recovered on same WebRTC session at IDR #{} ({} live frames)",
        lifecycle.curtain_frames,
        lifecycle.curtain_idr_index,
        lifecycle.curtain_pframes,
        lifecycle.recovery_idr_index,
        lifecycle.recovered_frames,
    ));
    Ok(())
}

/// Proposed behavior 1.4b: run the interactive click-to-target picker (`opendyv privacy pick
/// --block --json`) directly against the bright-magenta decoy window, assert the picker click
/// never reaches the decoy's JSONL log, verify the rule persists to isolated `OPENDYV_CONFIG_DIR`,
/// and run a subsequent `opendyv run` session (with NO `--deny-app` flag!) at both native
/// `1280x720` and downscaled `640x360` verifying 0 decoded magenta pixels and blocked decoy input.
#[allow(clippy::too_many_arguments)]
fn verify_interactive_picker_e2e(
    supervisor: &mut Supervisor,
    context: &Context,
    desktop: &mut Desktop<'_>,
    screen: ScreenCapture,
    fiducial_pid: u32,
    decoy_pid: u32,
    fiducial_log: &mut LogTail,
    decoy_log: &mut LogTail,
    fiducial_barrier_sock: &Path,
    decoy_barrier_sock: &Path,
    sync_extra: &mut dyn FnMut(&mut Supervisor) -> Result<()>,
    after_exit: &mut dyn FnMut(&mut Supervisor, Instant) -> Result<()>,
) -> Result<()> {
    let wait = context.timeout;
    let backend = desktop.backend_arg();
    let config_dir = make_empty_config_dir(supervisor.dir(), &format!("privacy-picker-e2e-{backend}-cfg"))?;

    let bounds = desktop.place_and_focus_decoy(supervisor, wait, decoy_pid, fiducial_pid, POS1_ORIGIN, POS1_SIZE)?;
    desktop.verify_screen_shows_magenta(supervisor, wait, screen, bounds, &format!("picker-{backend}"))?;
    // Park cursor outside decoy before picking so on Wayland any pointer-motion setup happens
    // cleanly before draining and invoking the picker.
    desktop.park_cursor(supervisor, wait, (EXPOSED_CELL_A.0 as i32, EXPOSED_CELL_A.1 as i32))?;
    desktop.drain_log(supervisor, decoy_log, decoy_barrier_sock, wait, "picker pre-drain decoy", sync_extra)?;
    desktop.drain_log(
        supervisor,
        fiducial_log,
        fiducial_barrier_sock,
        wait,
        "picker pre-drain fiducial",
        sync_extra,
    )?;

    let (cx, cy) = decoy_interior_point(bounds);
    let pick_res = match desktop.session {
        DisplayServer::X11 => run_picker_interactive(
            supervisor,
            context,
            &config_dir,
            &["privacy", "pick", "--block", "--json"],
            |sup, _| {
                sup.run("xdotool", ["mousemove", "--sync", &cx.to_string(), &cy.to_string()], deadline(wait)?)?;
                sup.run("xdotool", ["click", "1"], deadline(wait)?)?;
                Ok(())
            },
        )?,
        _ => {
            let input = desktop.wayland_input.as_mut().context("Wayland virtual input missing for picker")?;
            run_picker_interactive(
                supervisor,
                context,
                &config_dir,
                &["privacy", "pick", "--block", "--json"],
                |sup, _| {
                    input.send(sup, move |v| v.pointer_to(f64::from(cx), f64::from(cy)))?;
                    input.send(sup, |v| v.click_left())
                },
            )?
        }
    };
    ensure!(
        pick_res.success,
        "interactive picker --block failed: stdout={} stderr={}",
        pick_res.stdout,
        pick_res.stderr
    );
    let json: Value = serde_json::from_str(&pick_res.stdout).context("parse picker JSON")?;
    ensure!(json["outcome"] == "picked" && json["saved"] == true, "unexpected picker outcome: {json}");
    ensure!(json["rule"]["mode"] == "deny", "expected deny rule from picker: {json}");
    match desktop.session {
        DisplayServer::X11 => {
            ensure!(json["window"]["wm_class"] == DECOY_APP_ID, "wrong X11 picked wm_class: {json}");
        }
        _ => {
            ensure!(json["window"]["app_id"] == DECOY_APP_ID, "wrong Sway picked app_id: {json}");
        }
    }

    // Assert the picker click NEVER landed in the decoy's input log (drained before probing X11
    // grabs so the grab probe itself cannot emit synthetic NotifyGrab/NotifyUngrab Enter).
    let picker_events = desktop.drain_log(
        supervisor,
        decoy_log,
        decoy_barrier_sock,
        wait,
        "picker post-click decoy drain",
        sync_extra,
    )?;
    let leaked_input: Vec<_> = picker_events
        .iter()
        .filter(|ev| match desktop.session {
            // X11 sends synthetic EnterNotify(NotifyUngrab) when the picker releases its root
            // pointer grab; zero Button, Key, Scroll, or Motion events may reach the decoy.
            DisplayServer::X11 => !matches!(ev, Event::Enter { .. } | Event::Presented { .. }),
            _ => !matches!(
                ev,
                Event::Enter { .. } | Event::Motion { .. } | Event::Presented { .. } | Event::Modifiers(_)
            ),
        })
        .collect();
    ensure!(leaked_input.is_empty(), "picker click leaked into decoy input log ({backend}): {leaked_input:?}");
    if desktop.session == DisplayServer::X11 {
        verify_x11_grabs_free(supervisor, wait)?;
    }

    // Verify the persisted preferences.json file in isolated OPENDYV_CONFIG_DIR.
    let prefs_path = config_dir.join("preferences.json");
    let perms = fs::metadata(&prefs_path).context("missing persisted preferences.json")?.permissions().mode() & 0o777;
    ensure!(perms == 0o600, "persisted preferences.json permissions were {perms:o}, expected 0600");
    let saved_doc: Value = serde_json::from_str(&fs::read_to_string(&prefs_path)?)?;
    let rules = saved_doc["profiles"]["Default"]["app_rules"].as_array().context("missing Default app_rules")?;
    let expected_field = if desktop.session == DisplayServer::X11 { "wm_class" } else { "app_id" };
    ensure!(
        rules.len() == 1
            && rules[0]["mode"] == "deny"
            && rules[0].get("enabled").and_then(Value::as_bool).unwrap_or(true)
            && rules[0]["label"] == ""
            && rules[0]["match"][expected_field] == DECOY_APP_ID,
        "unexpected persisted picker rule in preferences.json: {saved_doc}"
    );

    // Launch subsequent `opendyv run` sessions with NO `--deny-app` flag (relying solely on the
    // persisted picker rule in OPENDYV_CONFIG_DIR) at both native 1280x720 and downscaled 640x360.
    for (max_width, expected_dims) in [(WIDTH, (WIDTH, HEIGHT)), (640, (640, 360))] {
        let tag = format!("{backend}-{}x{}", expected_dims.0, expected_dims.1);
        desktop.drain_log(
            supervisor,
            decoy_log,
            decoy_barrier_sock,
            wait,
            "picker stream pre-drain decoy",
            sync_extra,
        )?;
        desktop.drain_log(
            supervisor,
            fiducial_log,
            fiducial_barrier_sock,
            wait,
            "picker stream pre-drain fiducial",
            sync_extra,
        )?;

        let guard = ProtectedVideoGuard::new(expected_dims);
        let sway_boxes = sway_opaque_label_boxes(expected_dims, &[bounds]);
        if desktop.session == DisplayServer::Wayland {
            guard.set_opaque_mask_boxes(Some(sway_boxes.clone()));
        }
        let peer = MockPeer::inspecting_frames(guard.inspector());
        let name = format!("opendyv-privacy-picker-stream-{tag}");
        let mw = max_width.to_string();

        let frames_checked = with_mock(wait, peer, None, |runtime, server, peer, token| {
            let base = server.backend_base_url();
            // Intentionally NO `--deny-app` flag: protection must come from OPENDYV_CONFIG_DIR!
            let args = ["run", "--no-audio", "--no-ice-servers", "--backend-url", &base, "--max-width", &mw];
            let pid = supervisor.start_with(
                &name,
                context.app_bin,
                args,
                &[("OPENDYV_ACCESS_TOKEN", token), ("OPENDYV_CONFIG_DIR", config_dir.to_str().context("config_dir")?)],
                None,
            )?;
            supervisor.wait_for(wait, "picker-protected DataChannel", |_, _| {
                Ok(peer.observation().channel_opened.then_some(()))
            })?;
            check_requests(server, 0, &[(TBO_PRIMARY_PATH, 200), (SIGNALING_PATH, 200)])?;

            let _ = wait_for_new_frames(supervisor, wait, peer, 0, 3, "picker-protected initial frames")?;
            if desktop.session == DisplayServer::X11 {
                verify_exposed_fiducial_cells(
                    supervisor,
                    context,
                    peer,
                    expected_dims,
                    bounds,
                    &format!("picker-stream-{tag}"),
                )?;
            } else {
                verify_sway_output_masked(
                    supervisor,
                    context,
                    peer,
                    expected_dims,
                    &sway_boxes,
                    &format!("picker-stream-{tag}"),
                )?;
            }

            let mut wire = WireSession::new(runtime, peer, wait);
            let (dx_w, dy_w) = desktop_to_wire((f64::from(cx), f64::from(cy)), expected_dims);
            let mut click = CommandBody::empty(CommandKind::Click);
            click.button = Some("left".into());
            click.x = Some(dx_w);
            click.y = Some(dy_w);
            wire.send_one(supervisor, "picker-persisted-decoy-click", click, ExpectedResult::Blocked(&["denied_app"]))?;
            desktop.assert_no_events(
                supervisor,
                decoy_log,
                decoy_barrier_sock,
                wait,
                &format!("picker stream {tag} blocked decoy click"),
                sync_extra,
            )?;
            if desktop.session == DisplayServer::X11 {
                verify_exposed_click(
                    supervisor,
                    &mut wire,
                    fiducial_log,
                    wait,
                    "picker-persisted-exposed-click",
                    EXPOSED_CELL_A,
                    expected_dims,
                )?;
            }

            let cur = peer.observation().video.first().map_or(0, |v| v.frames);
            let needed = (cur + 3).max(MIN_PROTECTED_FRAMES_PER_SCALE) - cur;
            let _ = wait_for_new_frames(supervisor, wait, peer, cur, needed, "picker-protected steady frames")?;

            supervisor.check_daemons()?;
            let until = deadline(wait)?;
            let child = supervisor.expect_daemon_exit(pid)?;
            wire.send_stop(&format!("stop-picker-stream-{tag}"))?;
            supervisor.finish_expected_daemon(child, until)?;
            expect_closed(supervisor, peer, pid, until)?;

            let seen = peer.observation();
            let total = guard.verify_drained(&seen, MIN_PROTECTED_FRAMES_PER_SCALE)?;
            let log_text = fs::read_to_string(supervisor.dir().join("logs").join(format!("{name}.log")))?;
            verify_no_title_or_token_disclosure(&seen, &log_text, token)?;
            after_exit(supervisor, until)?;
            Ok(total)
        })?;

        (context.say)(&format!(
            "privacy interactive picker -> protected stream ({tag}): picker click consumed (0 decoy events), rule persisted (0600), subsequent session with no --deny-app checked {frames_checked} frames (0 magenta) and rejected decoy click"
        ));
    }
    Ok(())
}

fn lens_relative_box(dbounds: Rect, fbounds: Rect, dims: (u32, u32)) -> Option<PixelBox> {
    if fbounds.2 == 0 || fbounds.3 == 0 {
        return None;
    }
    let x0 = (dbounds.0 - fbounds.0).max(0) as u32;
    let y0 = (dbounds.1 - fbounds.1).max(0) as u32;
    let x1 = ((dbounds.0 + dbounds.2 as i32) - fbounds.0).clamp(0, fbounds.2 as i32) as u32;
    let y1 = ((dbounds.1 + dbounds.3 as i32) - fbounds.1).clamp(0, fbounds.3 as i32) as u32;
    if x0 >= x1 || y0 >= y1 {
        return None;
    }
    let sx0 = (u64::from(x0) * u64::from(dims.0) / u64::from(fbounds.2)) as u32;
    let sy0 = (u64::from(y0) * u64::from(dims.1) / u64::from(fbounds.3)) as u32;
    let sx1 = ((u64::from(x1) * u64::from(dims.0)).div_ceil(u64::from(fbounds.2)) as u32).min(dims.0);
    let sy1 = ((u64::from(y1) * u64::from(dims.1)).div_ceil(u64::from(fbounds.3)) as u32).min(dims.1);
    Some(PixelBox::new(sx0, sy0, sx1, sy1))
}

fn lens_sway_label_boxes(dims: (u32, u32), extra_rects: &[(PixelBox, usize, u32)]) -> Vec<PixelBox> {
    let full = PixelBox::new(0, 0, dims.0, dims.1);
    let mut boxes = Vec::new();
    for (len, max_scale) in [
        ("[REDACTED: Outside App Lens]".len(), 2u32),
        ("[PROTECTED WINDOW MOVING]".len(), 3u32),
        ("[APP LENS PAUSED]".len(), 3u32),
    ] {
        if let Some(b) = centered_label_box(full, dims, len, max_scale, 10) {
            boxes.push(b);
        }
    }
    for &(rect, len, max_scale) in extra_rects {
        if let Some(b) = centered_label_box(rect, dims, len, max_scale, 12) {
            boxes.push(b);
        }
    }
    boxes
}

fn place_lens_fiducial(
    desktop: &Desktop<'_>,
    supervisor: &mut Supervisor,
    wait: Duration,
    fiducial_pid: u32,
    origin: (i32, i32),
    size: (u32, u32),
) -> Result<Rect> {
    let initial = supervisor.wait_for(wait, "window tracker to observe lens fiducial", |sup, until| {
        let probe = probe_windows(sup, until)?;
        Ok(probe.windows.into_iter().find(|w| w.pid == Some(fiducial_pid)))
    })?;
    match desktop.session {
        DisplayServer::X11 => {
            let id = initial.id.to_string();
            supervisor.run(
                "xdotool",
                ["windowsize", "--sync", &id, &size.0.to_string(), &size.1.to_string()],
                deadline(wait)?,
            )?;
            supervisor.run(
                "xdotool",
                ["windowmove", "--sync", &id, &origin.0.to_string(), &origin.1.to_string()],
                deadline(wait)?,
            )?;
            supervisor.run("xdotool", ["windowactivate", "--sync", &id], deadline(wait)?)?;
        }
        _ => {
            desktop.swaymsg(
                supervisor,
                wait,
                &format!(
                    r#"[app_id="^{LENS_FIDUCIAL_APP_ID}$"] move container to workspace 1, floating enable, border none, resize set width {} px height {} px, move position {} {}, focus"#,
                    size.0, size.1, origin.0, origin.1
                ),
            )?;
        }
    }
    supervisor.wait_for(wait, "lens fiducial window to settle at target bounds", |sup, until| {
        let probe = probe_windows(sup, until)?;
        let Some(win) = probe.windows.iter().find(|w| w.pid == Some(fiducial_pid)) else {
            return Ok(None);
        };
        let id_ok = match desktop.session {
            DisplayServer::X11 => win.wm_class.as_deref() == Some(LENS_FIDUCIAL_APP_ID),
            _ => win.app_id.as_deref() == Some(LENS_FIDUCIAL_APP_ID),
        };
        if id_ok && win.is_visible && win.bounds == (origin.0, origin.1, size.0, size.1) {
            Ok(Some(win.bounds))
        } else {
            Ok(None)
        }
    })
}

fn lens_cell_local_center(win_size: (u32, u32), cell: Cell) -> (f64, f64) {
    let pattern = Pattern::new(win_size.0, win_size.1).expect("valid lens fiducial size");
    let (cx, cy) = pattern.cell_bounds(cell).expect("valid fiducial cell").center();
    (f64::from(cx), f64::from(cy))
}

#[allow(clippy::too_many_arguments)]
fn verify_lens_cell_click(
    supervisor: &mut Supervisor,
    wire: &mut WireSession<'_>,
    fiducial_log: &mut LogTail,
    wait: Duration,
    id: &str,
    win_size: (u32, u32),
    encoded_dims: (u32, u32),
    cell: Cell,
) -> Result<()> {
    let (local_x, local_y) = lens_cell_local_center(win_size, cell);
    let wire_x = local_x * f64::from(encoded_dims.0) / f64::from(win_size.0);
    let wire_y = local_y * f64::from(encoded_dims.1) / f64::from(win_size.1);

    let mut click = CommandBody::empty(CommandKind::Click);
    click.button = Some("left".into());
    click.x = Some(wire_x);
    click.y = Some(wire_y);
    wire.send_one(supervisor, id, click, ExpectedResult::Succeeded)?;

    let press = fiducial_log.wait(supervisor, wait, &format!("lens click press for {id}"), |ev| {
        matches!(ev, Event::Button { button: Button::Left, pressed: true, .. })
    })?;
    let _release = fiducial_log.wait(supervisor, wait, &format!("lens click release for {id}"), |ev| {
        matches!(ev, Event::Button { button: Button::Left, pressed: false, .. })
    })?;
    let Event::Button { x: Some(got_x), y: Some(got_y), .. } = press.event else {
        bail!("lens click {id} logged without coordinates: {:?}", press.event);
    };
    let dx = (got_x - local_x).abs();
    let dy = (got_y - local_y).abs();
    let pattern = Pattern::new(win_size.0, win_size.1).expect("valid lens pattern");
    let landed = pattern.cell_at(got_x.round().max(0.0) as u32, got_y.round().max(0.0) as u32);
    ensure!(
        landed == Some(cell) && dx <= 2.5 && dy <= 2.5,
        "lens click {id} (wire {wire_x:.1},{wire_y:.1} on {}x{} -> expected local {local_x:.1},{local_y:.1} cell {cell:?}) landed at ({got_x:.1},{got_y:.1}) cell {landed:?}",
        encoded_dims.0,
        encoded_dims.1
    );
    Ok(())
}

/// Proposed behavior 1.4a: `--app-lens` targeting a non-origin windowed fiducial target while an
/// overlapping bright-magenta decoy sits on top of it, exercising both native (`--max-width 1280`)
/// and downscaled (`--max-width 480`) resolutions before and after moving/resizing the target.
fn verify_app_lens_suite(
    supervisor: &mut Supervisor,
    context: &Context,
    desktop: &mut Desktop<'_>,
    screen: ScreenCapture,
    sync_extra: &mut dyn FnMut(&mut Supervisor) -> Result<()>,
    after_exit: &mut dyn FnMut(&mut Supervisor, Instant) -> Result<()>,
) -> Result<()> {
    let wait = context.timeout;
    let backend = desktop.backend_arg();

    if desktop.session == DisplayServer::Wayland {
        desktop.swaymsg(
            supervisor,
            wait,
            &format!(
                r#"for_window [app_id="^{LENS_FIDUCIAL_APP_ID}$"] "floating enable, border none, move position {} {}""#,
                LENS_POS1_ORIGIN.0, LENS_POS1_ORIGIN.1
            ),
        )?;
    }

    let fiducial_log_path = supervisor.dir().join(format!("lens-fiducial-{backend}.jsonl"));
    let fiducial_barrier_sock = supervisor.dir().join(format!("lens-fiducial-{backend}.sock"));
    let mut fiducial_log = LogTail::new(&fiducial_log_path);
    let fsize_arg = format!("{}x{}", LENS_POS1_SIZE.0, LENS_POS1_SIZE.1);
    let fpos_arg = format!("{},{}", LENS_POS1_ORIGIN.0, LENS_POS1_ORIGIN.1);
    let mut fiducial_args = vec![
        OsStr::new("--backend"),
        OsStr::new(backend),
        OsStr::new("--windowed"),
        OsStr::new("--undecorated"),
        OsStr::new("--app-id"),
        OsStr::new(LENS_FIDUCIAL_APP_ID),
        OsStr::new("--title"),
        OsStr::new(LENS_FIDUCIAL_TITLE),
        OsStr::new("--size"),
        OsStr::new(&fsize_arg),
        OsStr::new("--log"),
        fiducial_log_path.as_os_str(),
        OsStr::new("--barrier-sock"),
        fiducial_barrier_sock.as_os_str(),
    ];
    if desktop.session == DisplayServer::X11 {
        fiducial_args.extend([OsStr::new("--position"), OsStr::new(&fpos_arg)]);
    } else {
        fiducial_args.extend([OsStr::new("--redraw-ms"), OsStr::new("50")]);
    }
    let fiducial_pid = supervisor.start("opendyv-lab-lens-fiducial", context.lab_bin, fiducial_args)?;
    expect::presented(supervisor, &mut fiducial_log, wait, LENS_POS1_SIZE)?;

    let decoy_log_path = supervisor.dir().join(format!("lens-decoy-{backend}.jsonl"));
    let decoy_barrier_sock = supervisor.dir().join(format!("lens-decoy-{backend}.sock"));
    let mut decoy_log = LogTail::new(&decoy_log_path);
    let dsize_arg = format!("{}x{}", LENS_DECOY1_SIZE.0, LENS_DECOY1_SIZE.1);
    let dpos_arg = format!("{},{}", LENS_DECOY1_ORIGIN.0, LENS_DECOY1_ORIGIN.1);
    let mut decoy_args = vec![
        OsStr::new("--backend"),
        OsStr::new(backend),
        OsStr::new("--decoy"),
        OsStr::new("--app-id"),
        OsStr::new(DECOY_APP_ID),
        OsStr::new("--title"),
        OsStr::new(DECOY_TITLE),
        OsStr::new("--size"),
        OsStr::new(&dsize_arg),
        OsStr::new("--log"),
        decoy_log_path.as_os_str(),
        OsStr::new("--barrier-sock"),
        decoy_barrier_sock.as_os_str(),
    ];
    if desktop.session == DisplayServer::X11 {
        decoy_args.extend([OsStr::new("--always-on-top"), OsStr::new("--position"), OsStr::new(&dpos_arg)]);
    } else {
        decoy_args.extend([OsStr::new("--redraw-ms"), OsStr::new("50")]);
    }
    let decoy_pid = supervisor.start("opendyv-lab-lens-decoy", context.lab_bin, decoy_args)?;
    decoy_log.wait(supervisor, wait, "lens decoy window presented", |ev| matches!(ev, Event::Presented { .. }))?;

    let display = probe_displays(supervisor, deadline(wait)?)?.primary;

    let result = (|| -> Result<()> {
        for max_width in [WIDTH, 480u32] {
            run_app_lens_scale(
                supervisor,
                context,
                desktop,
                screen,
                &display,
                fiducial_pid as u32,
                decoy_pid as u32,
                &mut fiducial_log,
                &mut decoy_log,
                &fiducial_barrier_sock,
                &decoy_barrier_sock,
                sync_extra,
                after_exit,
                max_width,
            )?;
        }
        Ok(())
    })();

    let kill_decoy = supervisor.kill_daemon(decoy_pid, deadline(wait)?);
    let kill_fiducial = supervisor.kill_daemon(fiducial_pid, deadline(wait)?);
    if desktop.session == DisplayServer::Wayland {
        let _ = desktop.swaymsg(supervisor, wait, "workspace 1");
    }
    result?;
    kill_decoy?;
    kill_fiducial?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_app_lens_scale(
    supervisor: &mut Supervisor,
    context: &Context,
    desktop: &mut Desktop<'_>,
    screen: ScreenCapture,
    display: &DisplayInfo,
    fiducial_pid: u32,
    decoy_pid: u32,
    fiducial_log: &mut LogTail,
    decoy_log: &mut LogTail,
    fiducial_barrier_sock: &Path,
    decoy_barrier_sock: &Path,
    sync_extra: &mut dyn FnMut(&mut Supervisor) -> Result<()>,
    after_exit: &mut dyn FnMut(&mut Supervisor, Instant) -> Result<()>,
    max_width: u32,
) -> Result<()> {
    let wait = context.timeout;
    let backend = desktop.backend_arg();
    let enc1 = H264ScreenCapturer::lens_encoded_dimensions(
        WindowRect::new(LENS_POS1_ORIGIN.0, LENS_POS1_ORIGIN.1, LENS_POS1_SIZE.0, LENS_POS1_SIZE.1),
        display,
        max_width,
        4,
    )?;
    let enc2 = H264ScreenCapturer::lens_encoded_dimensions(
        WindowRect::new(LENS_POS2_ORIGIN.0, LENS_POS2_ORIGIN.1, LENS_POS2_SIZE.0, LENS_POS2_SIZE.1),
        display,
        max_width,
        4,
    )?;
    let dims1 = (enc1.width, enc1.height);
    let dims2 = (enc2.width, enc2.height);
    let tag = format!("{backend}-mw{max_width}-{}x{}->{}x{}", dims1.0, dims1.1, dims2.0, dims2.1);
    let config_dir = make_empty_config_dir(supervisor.dir(), &format!("privacy-lens-{backend}-mw{max_width}-cfg"))?;

    // Position 1: non-origin fiducial + overlapping bright-magenta decoy.
    let fbounds1 = place_lens_fiducial(desktop, supervisor, wait, fiducial_pid, LENS_POS1_ORIGIN, LENS_POS1_SIZE)?;
    let dbounds1 = desktop.place_and_focus_decoy(
        supervisor,
        wait,
        decoy_pid,
        fiducial_pid,
        LENS_DECOY1_ORIGIN,
        LENS_DECOY1_SIZE,
    )?;
    keep_decoy_above_on_x11(desktop, supervisor, wait, decoy_pid, fiducial_pid)?;
    desktop.verify_screen_shows_magenta(
        supervisor,
        wait,
        screen,
        dbounds1,
        &format!("lens-pos1-{backend}-mw{max_width}"),
    )?;
    desktop.drain_log(supervisor, decoy_log, decoy_barrier_sock, wait, "lens pos1 pre-drain decoy", sync_extra)?;
    desktop.drain_log(
        supervisor,
        fiducial_log,
        fiducial_barrier_sock,
        wait,
        "lens pos1 pre-drain fiducial",
        sync_extra,
    )?;

    let guard = ProtectedVideoGuard::new(dims1);
    let decoy_extra1: Vec<(PixelBox, usize, u32)> = lens_relative_box(dbounds1, fbounds1, dims1)
        .into_iter()
        .map(|rect| (rect, "[REDACTED: Outside App Lens]".len(), 2u32))
        .collect();
    let sway_boxes1 = lens_sway_label_boxes(dims1, &decoy_extra1);
    if desktop.session == DisplayServer::Wayland {
        guard.set_opaque_mask_boxes(Some(sway_boxes1.clone()));
    }
    let peer = MockPeer::inspecting_frames(guard.inspector());
    let name = format!("opendyv-privacy-lens-{backend}-mw{max_width}");
    let mw = max_width.to_string();

    let cell_tl = Cell { column: 1, row: 1 };
    let cell_br = Cell { column: 13, row: 8 };

    let frames_checked = with_mock(wait, peer, None, |runtime, server, peer, token| {
        let base = server.backend_base_url();
        let mut args = vec![
            "run",
            "--no-audio",
            "--no-ice-servers",
            "--backend-url",
            &base,
            "--max-width",
            &mw,
            "--app-lens",
            LENS_FIDUCIAL_APP_ID,
        ];
        if desktop.session == DisplayServer::Wayland {
            // Sway cannot list popups of the target app, so an app lens needs `--lens-children`
            // to show its target once other windows are off workspace 1 (`lens.rs`).
            args.push("--lens-children");
        }
        let pid = supervisor.start_with(
            &name,
            context.app_bin,
            args,
            &[("OPENDYV_ACCESS_TOKEN", token), ("OPENDYV_CONFIG_DIR", config_dir.to_str().context("config_dir")?)],
            None,
        )?;
        supervisor
            .wait_for(wait, "app-lens DataChannel", |_, _| Ok(peer.observation().channel_opened.then_some(())))?;
        check_requests(server, 0, &[(TBO_PRIMARY_PATH, 200), (SIGNALING_PATH, 200)])?;

        let _ = wait_for_new_frames(supervisor, wait, peer, 0, 2, &format!("app-lens pos1 frames ({tag})"))?;

        let mut wire = WireSession::new(runtime, peer, wait);
        let decoy_in_lens_1 = |d: Rect, f: Rect, enc: (u32, u32)| -> (f64, f64) {
            let (dx, dy) = decoy_interior_point(d);
            let lx = f64::from(dx - f.0) * f64::from(enc.0) / f64::from(f.2);
            let ly = f64::from(dy - f.1) * f64::from(enc.1) / f64::from(f.3);
            (lx, ly)
        };

        if desktop.session == DisplayServer::X11 {
            // Verify exposed fiducial cells inside the cropped lens match `Pattern::new(dims1)` and
            // decoy interior is masked opaque.
            let pat1 = Pattern::new(dims1.0, dims1.1).context("lens pat1")?;
            let rel_decoy1 = (dbounds1.0 - fbounds1.0, dbounds1.1 - fbounds1.1, dbounds1.2, dbounds1.3);
            let (dcx, dcy) = decoy_in_lens_1(dbounds1, fbounds1, dims1);
            wait_frame(supervisor, context, peer, &format!("X11 lens pos1 cropped fiducial ({tag})"), &|frame| {
                ensure!((frame.width, frame.height) == dims1, "unexpected lens dims {}x{}", frame.width, frame.height);
                let cmp = compare_cells_except(frame, &pat1, H264_CELL_TOLERANCE, |cell| {
                    let b = pat1.cell_bounds(cell).expect("cell");
                    let sx0 = b.left as i32 * fbounds1.2 as i32 / dims1.0 as i32;
                    let sy0 = b.top as i32 * fbounds1.3 as i32 / dims1.1 as i32;
                    let sx1 = b.right as i32 * fbounds1.2 as i32 / dims1.0 as i32;
                    let sy1 = b.bottom as i32 * fbounds1.3 as i32 / dims1.1 as i32;
                    let margin = 24;
                    sx0 < rel_decoy1.0 + rel_decoy1.2 as i32 + margin
                        && sx1 > rel_decoy1.0 - margin
                        && sy0 < rel_decoy1.1 + rel_decoy1.3 as i32 + margin
                        && sy1 > rel_decoy1.1 - margin
                })?;
                let center = frame.pixel(dcx as u32, dcy as u32);
                let neutral = center.r.abs_diff(center.g) <= 24 && center.g.abs_diff(center.b) <= 24;
                Ok(verdict(
                    cmp.checked >= 60 && cmp.matches() && neutral,
                    format!("lens pos1: {cmp}, decoy={center:?}"),
                ))
            })?;

            // Click on overlapping decoy (in lens coordinates) must be rejected with outside_geofence.
            let mut dclick = CommandBody::empty(CommandKind::Click);
            dclick.button = Some("left".into());
            dclick.x = Some(dcx);
            dclick.y = Some(dcy);
            wire.send_one(supervisor, "lens-pos1-decoy-click", dclick, ExpectedResult::Blocked(&["outside_geofence"]))?;
            // Click outside lens frame must also fail with outside_geofence.
            let mut oob = CommandBody::empty(CommandKind::Click);
            oob.button = Some("left".into());
            oob.x = Some(f64::from(dims1.0) + 40.0);
            oob.y = Some(f64::from(dims1.1) + 40.0);
            wire.send_one(supervisor, "lens-pos1-oob-click", oob, ExpectedResult::Blocked(&["outside_geofence"]))?;
            desktop.assert_no_events(
                supervisor,
                decoy_log,
                decoy_barrier_sock,
                wait,
                &format!("lens pos1 {tag} blocked decoy/oob clicks (decoy)"),
                sync_extra,
            )?;
            desktop.assert_no_events(
                supervisor,
                fiducial_log,
                fiducial_barrier_sock,
                wait,
                &format!("lens pos1 {tag} blocked decoy/oob clicks (fiducial)"),
                sync_extra,
            )?;

            // Legitimate lens clicks must map transparently to exact fiducial cells before move/resize.
            verify_lens_cell_click(
                supervisor,
                &mut wire,
                fiducial_log,
                wait,
                "lens-pos1-tl",
                LENS_POS1_SIZE,
                dims1,
                cell_tl,
            )?;
            verify_lens_cell_click(
                supervisor,
                &mut wire,
                fiducial_log,
                wait,
                "lens-pos1-br",
                LENS_POS1_SIZE,
                dims1,
                cell_br,
            )?;
            desktop.assert_no_events(
                supervisor,
                decoy_log,
                decoy_barrier_sock,
                wait,
                &format!("lens pos1 {tag} after exposed clicks"),
                sync_extra,
            )?;
        } else {
            // Sway: while decoy is visible on ws 1, full-lens shield protects against unowned popups.
            verify_sway_output_masked(
                supervisor,
                context,
                peer,
                dims1,
                &sway_boxes1,
                &format!("lens-pos1-shield-{tag}"),
            )?;
            let (dcx, dcy) = decoy_in_lens_1(dbounds1, fbounds1, dims1);
            let mut dclick = CommandBody::empty(CommandKind::Click);
            dclick.button = Some("left".into());
            dclick.x = Some(dcx);
            dclick.y = Some(dcy);
            wire.send_one(
                supervisor,
                "lens-pos1-sway-decoy-click",
                dclick,
                ExpectedResult::Blocked(&["outside_geofence", "masked_region"]),
            )?;
            desktop.assert_no_events(
                supervisor,
                decoy_log,
                decoy_barrier_sock,
                wait,
                &format!("lens pos1 sway {tag} blocked decoy click (decoy)"),
                sync_extra,
            )?;
            desktop.assert_no_events(
                supervisor,
                fiducial_log,
                fiducial_barrier_sock,
                wait,
                &format!("lens pos1 sway {tag} blocked decoy click (fiducial)"),
                sync_extra,
            )?;

            // Move decoy to hidden ws 2 -> shield lifts cleanly and full cropped fiducial appears!
            let pat1 = Pattern::new(dims1.0, dims1.1).context("sway lens pat1")?;
            guard.set_opaque_mask_mode(Some(OpaqueMaskMode::OpaqueOrFullFiducial {
                allowed_label_boxes: sway_boxes1,
                pattern: pat1,
                tolerance: H264_CELL_TOLERANCE,
                saw_fiducial: false,
            }));
            desktop.hide_decoy_on_sway(supervisor, wait, decoy_pid, fiducial_pid)?;
            verify_full_fiducial_frame(supervisor, context, peer, dims1, &format!("lens-pos1-sway-fiducial-{tag}"))?;
            guard.set_opaque_mask_mode(None);
            desktop.drain_log(
                supervisor,
                fiducial_log,
                fiducial_barrier_sock,
                wait,
                "lens sway pos1 pre-click drain",
                sync_extra,
            )?;

            // Verify exact coordinate remapping through the lens at Position 1.
            verify_lens_cell_click(
                supervisor,
                &mut wire,
                fiducial_log,
                wait,
                "lens-pos1-tl",
                LENS_POS1_SIZE,
                dims1,
                cell_tl,
            )?;
            verify_lens_cell_click(
                supervisor,
                &mut wire,
                fiducial_log,
                wait,
                "lens-pos1-br",
                LENS_POS1_SIZE,
                dims1,
                cell_br,
            )?;
            // Drain trailing events from the legitimate lens clicks, then verify an out-of-bounds
            // lens coordinate fails with outside_geofence and injects nothing into either window.
            desktop.drain_log(
                supervisor,
                fiducial_log,
                fiducial_barrier_sock,
                wait,
                "lens sway pos1 pre-oob fiducial drain",
                sync_extra,
            )?;
            let mut oob = CommandBody::empty(CommandKind::Click);
            oob.button = Some("left".into());
            oob.x = Some(f64::from(dims1.0) + 40.0);
            oob.y = Some(f64::from(dims1.1) + 40.0);
            wire.send_one(supervisor, "lens-pos1-oob-click", oob, ExpectedResult::Blocked(&["outside_geofence"]))?;
            desktop.assert_no_events(
                supervisor,
                decoy_log,
                decoy_barrier_sock,
                wait,
                &format!("lens pos1 sway {tag} blocked oob click (decoy)"),
                sync_extra,
            )?;
            desktop.assert_no_events(
                supervisor,
                fiducial_log,
                fiducial_barrier_sock,
                wait,
                &format!("lens pos1 sway {tag} blocked oob click (fiducial)"),
                sync_extra,
            )?;
        }

        // Phase 2: Move AND resize the target fiducial window mid-session to Position 2!
        // Allow intermediate resize dimensions (e.g. width resized before height, or old/new dims)
        // while keeping strict 0-magenta RGB/YUV checking on EVERY single frame!
        let enc_inter = H264ScreenCapturer::lens_encoded_dimensions(
            WindowRect::new(LENS_POS1_ORIGIN.0, LENS_POS1_ORIGIN.1, LENS_POS2_SIZE.0, LENS_POS2_SIZE.1),
            display,
            max_width,
            4,
        )?;
        let enc_w_only = H264ScreenCapturer::lens_encoded_dimensions(
            WindowRect::new(LENS_POS1_ORIGIN.0, LENS_POS1_ORIGIN.1, LENS_POS2_SIZE.0, LENS_POS1_SIZE.1),
            display,
            max_width,
            4,
        )?;
        let enc_h_only = H264ScreenCapturer::lens_encoded_dimensions(
            WindowRect::new(LENS_POS1_ORIGIN.0, LENS_POS1_ORIGIN.1, LENS_POS1_SIZE.0, LENS_POS2_SIZE.1),
            display,
            max_width,
            4,
        )?;
        guard.set_allowed_dims(vec![
            dims1,
            dims2,
            (enc_inter.width, enc_inter.height),
            (enc_w_only.width, enc_w_only.height),
            (enc_h_only.width, enc_h_only.height),
        ]);

        let fbounds2 = place_lens_fiducial(desktop, supervisor, wait, fiducial_pid, LENS_POS2_ORIGIN, LENS_POS2_SIZE)?;
        let dbounds2 = if desktop.session == DisplayServer::X11 {
            let d = desktop.place_and_focus_decoy(
                supervisor,
                wait,
                decoy_pid,
                fiducial_pid,
                LENS_DECOY2_ORIGIN,
                LENS_DECOY2_SIZE,
            )?;
            keep_decoy_above_on_x11(desktop, supervisor, wait, decoy_pid, fiducial_pid)?;
            desktop.verify_screen_shows_magenta(
                supervisor,
                wait,
                screen,
                d,
                &format!("lens-pos2-{backend}-mw{max_width}"),
            )?;
            Some(d)
        } else {
            None
        };

        // Wait until decoded frames settle at the new lens dimensions `dims2` and tighten guard.
        if desktop.session == DisplayServer::X11 {
            let dbounds2 = dbounds2.expect("X11 decoy pos2");
            let pat2 = Pattern::new(dims2.0, dims2.1).context("lens pat2")?;
            let rel_decoy2 = (dbounds2.0 - fbounds2.0, dbounds2.1 - fbounds2.1, dbounds2.2, dbounds2.3);
            let (dcx, dcy) = decoy_in_lens_1(dbounds2, fbounds2, dims2);
            wait_frame(supervisor, context, peer, &format!("X11 lens pos2 resized fiducial ({tag})"), &|frame| {
                if (frame.width, frame.height) != dims2 {
                    return Ok(Err(format!(
                        "waiting for resize {}x{}, saw {}x{}",
                        dims2.0, dims2.1, frame.width, frame.height
                    )));
                }
                let cmp = compare_cells_except(frame, &pat2, H264_CELL_TOLERANCE, |cell| {
                    let b = pat2.cell_bounds(cell).expect("cell");
                    let sx0 = b.left as i32 * fbounds2.2 as i32 / dims2.0 as i32;
                    let sy0 = b.top as i32 * fbounds2.3 as i32 / dims2.1 as i32;
                    let sx1 = b.right as i32 * fbounds2.2 as i32 / dims2.0 as i32;
                    let sy1 = b.bottom as i32 * fbounds2.3 as i32 / dims2.1 as i32;
                    let margin = 24;
                    sx0 < rel_decoy2.0 + rel_decoy2.2 as i32 + margin
                        && sx1 > rel_decoy2.0 - margin
                        && sy0 < rel_decoy2.1 + rel_decoy2.3 as i32 + margin
                        && sy1 > rel_decoy2.1 - margin
                })?;
                let center = frame.pixel(dcx as u32, dcy as u32);
                let neutral = center.r.abs_diff(center.g) <= 24 && center.g.abs_diff(center.b) <= 24;
                Ok(verdict(
                    cmp.checked >= 60 && cmp.matches() && neutral,
                    format!("lens pos2: {cmp}, decoy={center:?}"),
                ))
            })?;
            guard.set_expected_dims(dims2);
            desktop.drain_log(
                supervisor,
                fiducial_log,
                fiducial_barrier_sock,
                wait,
                "lens pos2 fiducial drain",
                sync_extra,
            )?;
            desktop.drain_log(supervisor, decoy_log, decoy_barrier_sock, wait, "lens pos2 decoy drain", sync_extra)?;

            let mut dclick = CommandBody::empty(CommandKind::Click);
            dclick.button = Some("left".into());
            dclick.x = Some(dcx);
            dclick.y = Some(dcy);
            wire.send_one(supervisor, "lens-pos2-decoy-click", dclick, ExpectedResult::Blocked(&["outside_geofence"]))?;
            desktop.assert_no_events(
                supervisor,
                decoy_log,
                decoy_barrier_sock,
                wait,
                &format!("lens pos2 {tag} blocked decoy click (decoy)"),
                sync_extra,
            )?;
            desktop.assert_no_events(
                supervisor,
                fiducial_log,
                fiducial_barrier_sock,
                wait,
                &format!("lens pos2 {tag} blocked decoy click (fiducial)"),
                sync_extra,
            )?;

            verify_lens_cell_click(
                supervisor,
                &mut wire,
                fiducial_log,
                wait,
                "lens-pos2-tl",
                LENS_POS2_SIZE,
                dims2,
                cell_tl,
            )?;
            verify_lens_cell_click(
                supervisor,
                &mut wire,
                fiducial_log,
                wait,
                "lens-pos2-br",
                LENS_POS2_SIZE,
                dims2,
                cell_br,
            )?;
            desktop.assert_no_events(
                supervisor,
                decoy_log,
                decoy_barrier_sock,
                wait,
                &format!("lens pos2 {tag} after exposed clicks"),
                sync_extra,
            )?;
        } else {
            let pat2 = Pattern::new(dims2.0, dims2.1).context("sway lens pat2")?;
            wait_frame(supervisor, context, peer, &format!("Sway lens pos2 resized fiducial ({tag})"), &|frame| {
                if (frame.width, frame.height) != dims2 {
                    return Ok(Err(format!(
                        "waiting for resize {}x{}, saw {}x{}",
                        dims2.0, dims2.1, frame.width, frame.height
                    )));
                }
                let cmp = compare_cells_tolerant(frame, &pat2, H264_CELL_TOLERANCE)?;
                Ok(verdict(cmp.matches(), format!("sway lens pos2: {cmp}")))
            })?;
            guard.set_expected_dims(dims2);
            desktop.drain_log(
                supervisor,
                fiducial_log,
                fiducial_barrier_sock,
                wait,
                "lens sway pos2 fiducial drain",
                sync_extra,
            )?;

            // Verify exact coordinate remapping through the resized/moved lens!
            verify_lens_cell_click(
                supervisor,
                &mut wire,
                fiducial_log,
                wait,
                "lens-pos2-tl",
                LENS_POS2_SIZE,
                dims2,
                cell_tl,
            )?;
            verify_lens_cell_click(
                supervisor,
                &mut wire,
                fiducial_log,
                wait,
                "lens-pos2-br",
                LENS_POS2_SIZE,
                dims2,
                cell_br,
            )?;

            // Now bring the overlapping decoy back onto ws 1 and verify Sway immediately re-shields
            // the resized lens with 0 magenta and ZERO unchecked transition frames!
            // Wait for a fresh decoded frame boundary right before moving the decoy so the move
            // lands cleanly between capture ticks rather than mid-encode of a pre-move frame.
            let pre_reshield_frames = guard.checked_frames();
            supervisor.wait_for(wait, &format!("fresh frame before Sway lens reshield ({tag})"), |sup, _| {
                sup.check_daemons()?;
                Ok((guard.checked_frames() > pre_reshield_frames).then_some(()))
            })?;
            // `dbounds1` already reflects Sway's framing (e.g. 2 px border per side) for the same
            // client size (`LENS_DECOY2_SIZE == LENS_DECOY1_SIZE`).
            let expected_dbounds2 = (LENS_DECOY2_ORIGIN.0, LENS_DECOY2_ORIGIN.1, dbounds1.2, dbounds1.3);
            let expected_decoy_extra2: Vec<(PixelBox, usize, u32)> =
                lens_relative_box(expected_dbounds2, fbounds2, dims2)
                    .into_iter()
                    .map(|rect| (rect, "[REDACTED: Outside App Lens]".len(), 2u32))
                    .collect();
            let sway_boxes2 = lens_sway_label_boxes(dims2, &expected_decoy_extra2);
            // Record the reshield cutoff BEFORE starting the move so no post-trigger frame
            // (even during `place_and_focus_decoy`'s settle poll) can remain unshielded.
            let before_reshield_at = Instant::now();
            guard.set_opaque_mask_mode(Some(OpaqueMaskMode::FullFiducialToOpaque {
                allowed_label_boxes: sway_boxes2.clone(),
                pattern: pat2,
                tolerance: H264_CELL_TOLERANCE,
                saw_opaque: false,
                fiducial_cutoff_at: before_reshield_at,
            }));
            let dbounds2 = desktop.place_and_focus_decoy(
                supervisor,
                wait,
                decoy_pid,
                fiducial_pid,
                LENS_DECOY2_ORIGIN,
                LENS_DECOY2_SIZE,
            )?;
            ensure!(
                dbounds2 == expected_dbounds2,
                "unexpected Sway lens decoy pos2 bounds {dbounds2:?} != {expected_dbounds2:?}"
            );
            desktop.verify_screen_shows_magenta(
                supervisor,
                wait,
                screen,
                dbounds2,
                &format!("lens-pos2-sway-{max_width}"),
            )?;
            verify_sway_output_masked(
                supervisor,
                context,
                peer,
                dims2,
                &sway_boxes2,
                &format!("lens-pos2-sway-reshield-{tag}"),
            )?;
            guard.set_opaque_mask_boxes(Some(sway_boxes2));
            desktop.drain_log(
                supervisor,
                decoy_log,
                decoy_barrier_sock,
                wait,
                "lens sway pos2 reshield decoy drain",
                sync_extra,
            )?;
            desktop.drain_log(
                supervisor,
                fiducial_log,
                fiducial_barrier_sock,
                wait,
                "lens sway pos2 reshield fiducial drain",
                sync_extra,
            )?;

            let (dcx, dcy) = decoy_in_lens_1(dbounds2, fbounds2, dims2);
            let mut dclick = CommandBody::empty(CommandKind::Click);
            dclick.button = Some("left".into());
            dclick.x = Some(dcx);
            dclick.y = Some(dcy);
            wire.send_one(
                supervisor,
                "lens-pos2-sway-decoy-click",
                dclick,
                ExpectedResult::Blocked(&["outside_geofence", "masked_region"]),
            )?;
            desktop.assert_no_events(
                supervisor,
                decoy_log,
                decoy_barrier_sock,
                wait,
                &format!("lens pos2 sway {tag} blocked decoy click (decoy)"),
                sync_extra,
            )?;
            desktop.assert_no_events(
                supervisor,
                fiducial_log,
                fiducial_barrier_sock,
                wait,
                &format!("lens pos2 sway {tag} blocked decoy click (fiducial)"),
                sync_extra,
            )?;
        }

        let cur = peer.observation().video.first().map_or(0, |v| v.frames);
        let needed = (cur + 3).max(MIN_PROTECTED_FRAMES_PER_SCALE) - cur;
        let _ =
            wait_for_new_frames(supervisor, wait, peer, cur, needed, &format!("app-lens pos2 steady frames ({tag})"))?;

        supervisor.check_daemons()?;
        let until = deadline(wait)?;
        let child = supervisor.expect_daemon_exit(pid)?;
        wire.send_stop(&format!("stop-lens-{backend}-mw{max_width}"))?;
        supervisor.finish_expected_daemon(child, until)?;
        expect_closed(supervisor, peer, pid, until)?;

        let seen = peer.observation();
        let total = guard.verify_drained_final_dims(&seen, MIN_PROTECTED_FRAMES_PER_SCALE, dims2)?;
        let log_text = fs::read_to_string(supervisor.dir().join("logs").join(format!("{name}.log")))?;
        verify_no_title_or_token_disclosure(&seen, &log_text, token)?;
        after_exit(supervisor, until)?;
        Ok(total)
    })?;

    (context.say)(&format!(
        "privacy App Lens ({tag}): {frames_checked} decoded H.264 frames checked through drain (0 magenta RGB/YUV), overlapping decoy protected, lens clicks hit exact fiducial cells before and after move/resize"
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_rect_covering_expands_and_clamps_to_display() {
        let r = normalized_rect_covering((243, 147, 315, 213), 6);
        let back = rect_from_normalized(r);
        assert!(back.0 <= 243 - 6 && back.1 <= 147 - 6);
        assert!(back.0 + back.2 as i32 >= 243 + 315 + 6);
        assert!(back.1 + back.3 as i32 >= 147 + 213 + 6);

        let clamped = normalized_rect_covering((0, 0, WIDTH, HEIGHT), 20);
        assert_eq!(clamped, [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn lens_cell_local_center_matches_pattern_cells() {
        for size in [LENS_POS1_SIZE, LENS_POS2_SIZE] {
            let pat = Pattern::new(size.0, size.1).unwrap();
            for cell in [Cell { column: 1, row: 1 }, Cell { column: 13, row: 8 }] {
                let (cx, cy) = lens_cell_local_center(size, cell);
                assert_eq!(pat.cell_at(cx as u32, cy as u32), Some(cell));
            }
        }
    }
}
