use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use opendyv_lab::fiducial::Pattern;
use opendyv_lab::mock::{MockConfig, MockPeer, MockServer, SIGNALING_PATH, TBO_PRIMARY_PATH};
use opendyv_lab::privacy_check::{
    MAGENTA, PixelBox, ProtectedVideoGuard, assert_no_magenta, assert_region_masked_opaque, assert_video_drained_clean,
    centered_label_box, scan_magenta, scan_magenta_rgb,
};
use opendyv_lab::record::{Button, Event};
use opendyv_platform::DisplayServer;
use opendyv_platform::ghost::bridge::InputWorker;
use opendyv_protocol::{ClientEvent, CommandBody, CommandKind, CommandPoint, parse_dsl_line};
use serde_json::json;
use tokio::time::timeout;

use super::privacy::{
    DECOY_APP_ID, Desktop, EXPOSED_CELL_A, ExpectedResult, MIN_POSITIVE_MAGENTA_RGB, MIN_POSITIVE_MAGENTA_YUV,
    MIN_PROTECTED_FRAMES_PER_SCALE, POS1_ORIGIN, POS1_SIZE, WireSession, cell_overlaps_decoy, decoy_interior_point,
    desktop_to_wire, make_empty_config_dir, scale_rect_to_frame, verify_exposed_click, verify_exposed_fiducial_cells,
    verify_full_fiducial_frame, verify_no_title_or_token_disclosure, verify_sway_output_masked, wait_for_new_frames,
};
use super::{ScreenCapture, check_requests, expect_closed, synthetic_token, verdict, wait_frame, with_mock};
use crate::capture::{Frame, compare_cells_except, compare_cells_tolerant};
use crate::expect::{self, LogTail};
use crate::supervisor::{Supervisor, deadline, describe_status, process_group_empty};
use crate::windows::{Rect, probe_windows};
use crate::{Context, H264_CELL_TOLERANCE, HEIGHT, WIDTH};

const UNKNOWN_BASE_APP_ID: &str = "opendyv-unknown-base";
const UNKNOWN_BASE_TITLE: &str = "OpenDyv Unknown Base";
const UNKNOWN_POPUP_APP_ID: &str = "opendyv-unknown-popup";
const UNKNOWN_POPUP_TITLE: &str = "Secret Unknown Popup 43210";

const APP_ALPHA_ID: &str = "opendyv-app-alpha";
const APP_ALPHA_TITLE: &str = "Synthetic App Alpha";
const APP_BETA_ID: &str = "opendyv-app-beta";
const APP_BETA_TITLE: &str = "Synthetic App Beta";
const NOTES_APP_ID: &str = "opendyv-notes-editor";
const NOTES_TITLE: &str = "Synthetic Notes Editor";
const TERMINAL_APP_ID: &str = "Alacritty";
const TERMINAL_TITLE: &str = "Synthetic Lab Terminal";

const GUI_SELF_PROMPT: &str = "Verify launcher self-masking";

const A11Y_APP_ID: &str = "opendyv-a11y-password";
const A11Y_TITLE: &str = "Synthetic Password Form";
const A11Y_WIN_ORIGIN: (i32, i32) = (181, 123);
const A11Y_WIN_SIZE: (u32, u32) = (520, 320);
// Odd non-16px-aligned client-relative password box inside the non-origin password window so both
// X11 screen coordinates and Wayland client_origin + window-relative coordinates are exercised.
const A11Y_FIELD_RECT: (i32, i32, u32, u32) = (103, 87, 275, 93);
const A11Y_PAD_PX: i32 = 8;
const MIN_A11Y_MAGENTA_RGB: usize = 10_000;
const MIN_A11Y_MAGENTA_YUV: usize = 2_000;

pub type CloseGui = fn(&mut Supervisor, i32, Instant) -> Result<()>;

fn write_preferences(config_dir: &Path, value: &serde_json::Value) -> Result<()> {
    let path = config_dir.join("preferences.json");
    let text = serde_json::to_string_pretty(value)?;
    fs::write(&path, text)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

fn verify_no_secret_in_output(
    seen: &opendyv_lab::mock::PeerObservation,
    log_text: &str,
    secret_titles: &[&str],
    token: &str,
) -> Result<()> {
    verify_no_title_or_token_disclosure(seen, log_text, token)?;
    for &secret_title in secret_titles {
        for raw in &seen.command_result_messages {
            let text = String::from_utf8_lossy(raw);
            ensure!(!text.contains(secret_title), "command results disclosed title {secret_title:?}: {text}");
        }
        for text in &seen.unparsed {
            ensure!(
                !text.contains(secret_title),
                "unparsed DataChannel message disclosed title {secret_title:?}: {text}"
            );
        }
        for event in &seen.received {
            let text = serde_json::to_string(event)?;
            ensure!(!text.contains(secret_title), "client event disclosed title {secret_title:?}: {text}");
        }
        ensure!(!log_text.contains(secret_title), "opendyv run log disclosed title {secret_title:?}");
    }
    Ok(())
}

fn labeled_boxes_for_rect(rect: Rect, dims: (u32, u32), label: &str) -> Vec<PixelBox> {
    let text = format!("[REDACTED: {label}]");
    centered_label_box(scale_rect_to_frame(rect, dims), dims, text.len(), 2, 12).into_iter().collect()
}

fn sway_labeled_boxes(dims: (u32, u32), window_rect: Rect, label: &str) -> Vec<PixelBox> {
    let text = format!("[REDACTED: {label}]");
    let mut boxes = Vec::with_capacity(2);
    if let Some(full) = centered_label_box(PixelBox::new(0, 0, dims.0, dims.1), dims, text.len(), 2, 8) {
        boxes.push(full);
    }
    if let Some(win) = centered_label_box(scale_rect_to_frame(window_rect, dims), dims, text.len(), 2, 12) {
        boxes.push(win);
    }
    boxes
}

/// Parses the latest `[privacy #<code>] "<prompt>" -> reply [y <code> / n]:` prompt from `buf`
/// starting at `search_from`, returning `(code, prompt_text, next_offset)` once complete.
fn parse_privacy_prompt(buf: &str, search_from: usize) -> Option<(String, String, usize)> {
    let slice = buf.get(search_from..)?;
    let prefix = "[privacy #";
    let start = slice.find(prefix)?;
    let after_prefix = &slice[start + prefix.len()..];
    let code_end = after_prefix.find(']')?;
    let code = &after_prefix[..code_end];
    if code.is_empty() || !code.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let after_bracket = &after_prefix[code_end + 1..];
    let marker = format!("-> reply [y {code} / n]:");
    let marker_pos = after_bracket.find(&marker)?;
    let prompt_text = after_bracket[..marker_pos].trim().trim_matches('"').to_owned();
    let next_offset = search_from + start + prefix.len() + code_end + 1 + marker_pos + marker.len();
    Some((code.to_owned(), prompt_text, next_offset))
}

fn read_pty_available(pty: &mut File, buf: &mut String) -> Result<()> {
    let mut chunk = [0u8; 4096];
    loop {
        match pty.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.push_str(&String::from_utf8_lossy(&chunk[..n])),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if err.raw_os_error() == Some(libc::EIO) => break,
            Err(err) => return Err(err).context("cannot read PTY output"),
        }
    }
    Ok(())
}

fn wait_for_privacy_prompt(
    supervisor: &mut Supervisor,
    pty: &mut File,
    buf: &mut String,
    cursor: &mut usize,
    expected_substring: &str,
    wait: Duration,
    what: &str,
) -> Result<String> {
    let (code, text, next) = supervisor.wait_for(wait, what, |sup, _| {
        sup.check_daemons()?;
        read_pty_available(pty, buf)?;
        Ok(parse_privacy_prompt(buf, *cursor))
    })?;
    *cursor = next;
    ensure!(
        text.contains(expected_substring),
        "expected local privacy prompt containing {expected_substring:?}, got {text:?}"
    );
    Ok(code)
}

fn write_pty_line(pty: &mut File, line: &str) -> Result<()> {
    pty.write_all(line.as_bytes())?;
    pty.flush()?;
    Ok(())
}

/// Keeps a floating window above the fullscreen fiducial window on X11 (Openbox treats undecorated
/// monitor-sized windows as legacy fullscreen unless pinned below).
fn stack_window_above_fiducial_on_x11(
    desktop: &Desktop<'_>,
    supervisor: &mut Supervisor,
    wait: Duration,
    top_pid: u32,
    fiducial_pid: u32,
) -> Result<()> {
    if desktop.session != DisplayServer::X11 {
        return Ok(());
    }
    let probe = probe_windows(supervisor, deadline(wait)?)?;
    let top = probe
        .windows
        .iter()
        .find(|w| w.pid == Some(top_pid) && w.is_visible)
        .context("top window missing for X11 stacking")?;
    let fiducial = probe
        .windows
        .iter()
        .find(|w| w.pid == Some(fiducial_pid) && w.is_visible)
        .context("fiducial window missing for X11 stacking")?;
    let fhex = format!("{:#x}", fiducial.id);
    let thex = format!("{:#x}", top.id);
    supervisor.run("wmctrl", ["-i", "-r", &fhex, "-b", "remove,fullscreen"], deadline(wait)?)?;
    supervisor.run("wmctrl", ["-i", "-r", &fhex, "-b", "add,below"], deadline(wait)?)?;
    supervisor.run("wmctrl", ["-i", "-r", &thex, "-b", "add,above"], deadline(wait)?)?;
    supervisor.run("xdotool", ["windowraise", &top.id.to_string()], deadline(wait)?)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn place_and_focus_window(
    desktop: &Desktop<'_>,
    supervisor: &mut Supervisor,
    wait: Duration,
    win_pid: u32,
    below_pid: Option<u32>,
    app_id: &str,
    title: &str,
    origin: (i32, i32),
    client_size: (u32, u32),
    sway_border_px: u32,
) -> Result<Rect> {
    let initial = supervisor.wait_for(wait, &format!("window tracker to observe {app_id}"), |sup, until| {
        let probe = probe_windows(sup, until)?;
        Ok(probe.windows.into_iter().find(|w| w.pid == Some(win_pid)))
    })?;
    let sway_place_cmd = match desktop.session {
        DisplayServer::X11 => {
            let id = initial.id.to_string();
            supervisor.run(
                "xdotool",
                ["windowsize", "--sync", &id, &client_size.0.to_string(), &client_size.1.to_string()],
                deadline(wait)?,
            )?;
            supervisor.run(
                "xdotool",
                ["windowmove", "--sync", &id, &origin.0.to_string(), &origin.1.to_string()],
                deadline(wait)?,
            )?;
            supervisor.run("xdotool", ["windowactivate", "--sync", &id], deadline(wait)?)?;
            None
        }
        _ => {
            let outer_w = client_size.0 + sway_border_px * 2;
            let outer_h = client_size.1 + sway_border_px * 2;
            let border_cmd =
                if sway_border_px == 0 { "border none".to_owned() } else { format!("border pixel {sway_border_px}") };
            let cmd = format!(
                r#"[pid={win_pid}] move container to workspace 1, floating enable, {border_cmd}, resize set width {outer_w} px height {outer_h} px, move position {} {}, focus"#,
                origin.0, origin.1
            );
            desktop.swaymsg(supervisor, wait, &cmd)?;
            Some(cmd)
        }
    };
    let mut last_sway_apply = Instant::now();
    supervisor.wait_for(wait, &format!("{app_id} to settle with focus"), |sup, until| {
        let probe = probe_windows(sup, until)?;
        let Some(win) = probe.windows.iter().find(|w| w.pid == Some(win_pid)) else {
            return Ok(None);
        };
        let z_ok = match below_pid {
            Some(pid) => {
                probe.windows.iter().find(|w| w.pid == Some(pid)).is_some_and(|below| win.z_index < below.z_index)
            }
            None => true,
        };
        let id_ok = match desktop.session {
            DisplayServer::X11 => win.wm_class.as_deref() == Some(app_id),
            _ => win.app_id.as_deref() == Some(app_id),
        };
        let pos_ok = (win.bounds.0 - origin.0).abs() <= 8
            && (win.bounds.1 - origin.1).abs() <= 40
            && win.bounds.2 >= client_size.0
            && win.bounds.3 >= client_size.1
            && win.bounds.2 <= client_size.0 + 40
            && win.bounds.3 <= client_size.1 + 60;
        if id_ok && win.title.as_deref() == Some(title) && win.is_visible && win.is_focused && z_ok && pos_ok {
            Ok(Some(win.bounds))
        } else {
            // If an initial Sway tiled configure commit landed after the first swaymsg, re-apply
            // the floating placement command so the container converges instead of stalling.
            if let Some(cmd) = sway_place_cmd.as_deref()
                && last_sway_apply.elapsed() >= Duration::from_millis(250)
            {
                sup.run("swaymsg", ["--raw", cmd], until)?;
                last_sway_apply = Instant::now();
            }
            Ok(None)
        }
    })
}

fn spawn_fiducial_window(
    desktop: &Desktop<'_>,
    supervisor: &mut Supervisor,
    context: &Context,
    tag: &str,
    app_id: &str,
    title: &str,
) -> Result<(i32, LogTail, PathBuf)> {
    let wait = context.timeout;
    let backend = desktop.backend_arg();
    let log_path = supervisor.dir().join(format!("privacy-ctrl-{tag}-fiducial.jsonl"));
    let barrier_sock = supervisor.dir().join(format!("privacy-ctrl-{tag}-fiducial.sock"));
    let mut log = LogTail::new(&log_path);
    let mut args = vec![
        OsStr::new("--backend"),
        OsStr::new(backend),
        OsStr::new("--windowed"),
        OsStr::new("--app-id"),
        OsStr::new(app_id),
        OsStr::new("--title"),
        OsStr::new(title),
        OsStr::new("--log"),
        log_path.as_os_str(),
        OsStr::new("--barrier-sock"),
        barrier_sock.as_os_str(),
    ];
    if desktop.session == DisplayServer::X11 {
        args.extend([OsStr::new("--undecorated"), OsStr::new("--position"), OsStr::new("0,0")]);
    } else {
        args.extend([OsStr::new("--redraw-ms"), OsStr::new("50")]);
    }
    let pid = supervisor.start(&format!("opendyv-lab-ctrl-{tag}"), context.lab_bin, args)?;
    expect::presented(supervisor, &mut log, wait, (WIDTH, HEIGHT))?;
    let _win = desktop.ensure_fiducial_bounds(supervisor, wait, pid as u32)?;
    Ok((pid, log, barrier_sock))
}

/// 1.5a: With Wayland window tracking unavailable and `--deny-app`, `opendyv run` must exit
/// nonzero BEFORE sending any signaling offer to `MockServer`, distinguishing the intended
/// privacy refusal from unrelated startup errors.
fn verify_wayland_tracking_unavailable(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
    let wait = context.timeout;
    let config_dir = make_empty_config_dir(supervisor.dir(), "privacy-wl-failclosed-cfg")?;
    let saved_swaysock = supervisor.remove_env("SWAYSOCK").context("Wayland session missing $SWAYSOCK")?;

    let outcome = with_mock(wait, MockPeer::new(), None, |_runtime, server, peer, token| {
        let base = server.backend_base_url();
        let cfg = config_dir.to_str().context("config_dir")?;

        // Case 1: $SWAYSOCK unset (simulates a Wayland compositor lacking window-geometry IPC).
        let before_unset = server.requests().len();
        let out_unset = supervisor.try_run_named_with(
            "opendyv-wl-no-tracker",
            context.app_bin,
            ["run", "--no-audio", "--no-ice-servers", "--backend-url", &base, "--deny-app", DECOY_APP_ID],
            &[("OPENDYV_ACCESS_TOKEN", token), ("OPENDYV_CONFIG_DIR", cfg)],
            deadline(wait)?,
        )?;
        ensure!(
            libc::WIFEXITED(out_unset.status) && !out_unset.success(),
            "expected nonzero exit without $SWAYSOCK, got {}",
            describe_status(out_unset.status)
        );
        ensure!(
            !out_unset.stderr.contains(token) && !out_unset.stdout_text().contains(token),
            "fail-closed run exposed synthetic access token"
        );
        ensure!(
            out_unset.stderr.contains("The privacy policy cannot be enforced here, so the session did not start")
                && out_unset.stderr.contains("--ghost"),
            "unexpected stderr for missing Wayland window tracker (expected privacy policy refusal naming --ghost): {}",
            out_unset.stderr
        );
        check_requests(server, before_unset, &[(TBO_PRIMARY_PATH, 200)])?;
        let unset_reqs = &server.requests()[before_unset..];
        ensure!(!peer.observation().channel_opened && peer.observation().video.is_empty(), "peer received media");

        // Case 2: $SWAYSOCK served by a foreign process (must be refused before signaling).
        let stray_path = supervisor.dir().join("stray-privacy-sway.sock");
        let _listener = UnixListener::bind(&stray_path).context("cannot bind stray sway socket")?;
        supervisor.set_env("SWAYSOCK", &stray_path);
        let before_stray = server.requests().len();
        let out_stray = supervisor.try_run_named_with(
            "opendyv-wl-stray-sway",
            context.app_bin,
            ["run", "--no-audio", "--no-ice-servers", "--backend-url", &base, "--deny-app", DECOY_APP_ID],
            &[("OPENDYV_ACCESS_TOKEN", token), ("OPENDYV_CONFIG_DIR", cfg)],
            deadline(wait)?,
        )?;
        ensure!(
            libc::WIFEXITED(out_stray.status) && !out_stray.success(),
            "expected nonzero exit with stray $SWAYSOCK, got {}",
            describe_status(out_stray.status)
        );
        ensure!(
            !out_stray.stderr.contains(token) && !out_stray.stdout_text().contains(token),
            "stray-socket fail-closed run exposed synthetic access token"
        );
        ensure!(
            out_stray.stderr.contains("The privacy policy cannot be enforced here, so the session did not start")
                && out_stray.stderr.contains("another compositor"),
            "unexpected stderr for stray $SWAYSOCK (expected privacy policy refusal naming another compositor): {}",
            out_stray.stderr
        );
        check_requests(server, before_stray, &[(TBO_PRIMARY_PATH, 200)])?;
        let stray_reqs = &server.requests()[before_stray..];
        ensure!(!peer.observation().channel_opened && peer.observation().video.is_empty(), "peer received media");

        Ok((unset_reqs.len(), stray_reqs.len()))
    });

    supervisor.set_env("SWAYSOCK", saved_swaysock);
    let (unset_http, stray_http) = outcome?;
    (context.say)(&format!(
        "privacy fail-closed (wayland): --deny-app exited nonzero before signaling both with $SWAYSOCK unset ({unset_http} non-signaling reqs, 0 offers) and with a foreign $SWAYSOCK ({stray_http} non-signaling reqs, 0 offers)"
    ));
    Ok(())
}

/// 1.5b: With `--mask-unknown-windows`, a fresh bright-magenta popup spawned mid-session is masked
/// from its very first visible frame and all input to it is blocked, at both native 1280x720 and
/// downscaled `--max-width 640`, with an unmasked positive control.
#[allow(clippy::too_many_arguments)]
fn verify_mask_unknown_windows(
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
                r#"for_window [app_id="^{UNKNOWN_POPUP_APP_ID}$"] "floating enable, border pixel 2, move position {} {}""#,
                POS1_ORIGIN.0, POS1_ORIGIN.1
            ),
        )?;
    }

    let (fiducial_pid, mut fiducial_log, fiducial_sock) =
        spawn_fiducial_window(desktop, supervisor, context, "unknown", UNKNOWN_BASE_APP_ID, UNKNOWN_BASE_TITLE)?;

    let result = (|| -> Result<()> {
        // Positive control: without --mask-unknown-windows, spawning the fresh popup mid-session
        // streams bright magenta to MockPeer and delivers clicks to the popup's JSONL log.
        {
            let cfg_dir = make_empty_config_dir(supervisor.dir(), &format!("privacy-unknown-pos-{backend}"))?;
            let detected_rgb = Arc::new(AtomicUsize::new(0));
            let detected_yuv = Arc::new(AtomicUsize::new(0));
            let rejected = Arc::new(AtomicBool::new(false));
            let (rgb_ref, yuv_ref, rej_ref) =
                (Arc::clone(&detected_rgb), Arc::clone(&detected_yuv), Arc::clone(&rejected));
            let peer = MockPeer::inspecting_frames(Arc::new(move |decoded| {
                let report = scan_magenta(decoded);
                rgb_ref.fetch_max(report.rgb_pixels, Ordering::AcqRel);
                yuv_ref.fetch_max(report.yuv_samples, Ordering::AcqRel);
                if assert_no_magenta(decoded).is_err() {
                    rej_ref.store(true, Ordering::Release);
                }
                Ok(())
            }));

            let popup_log_path = supervisor.dir().join(format!("privacy-unknown-pos-popup-{backend}.jsonl"));
            let popup_sock = supervisor.dir().join(format!("privacy-unknown-pos-popup-{backend}.sock"));
            let mut popup_log = LogTail::new(&popup_log_path);

            let mut popup_pid: Option<i32> = None;
            let pos_res = with_mock(wait, peer, None, |runtime, server, peer, token| {
                let base = server.backend_base_url();
                let name = format!("opendyv-unknown-pos-{backend}");
                let pid = supervisor.start_with(
                    &name,
                    context.app_bin,
                    ["run", "--no-audio", "--no-ice-servers", "--backend-url", &base],
                    &[("OPENDYV_ACCESS_TOKEN", token), ("OPENDYV_CONFIG_DIR", cfg_dir.to_str().context("cfg")?)],
                    None,
                )?;
                supervisor.wait_for(wait, "unknown positive-control DataChannel", |_, _| {
                    Ok(peer.observation().channel_opened.then_some(()))
                })?;
                verify_full_fiducial_frame(supervisor, context, peer, (WIDTH, HEIGHT), "unknown-pos-before")?;

                let size_arg = format!("{}x{}", POS1_SIZE.0, POS1_SIZE.1);
                let pos_arg = format!("{},{}", POS1_ORIGIN.0, POS1_ORIGIN.1);
                let mut pargs = vec![
                    OsStr::new("--backend"),
                    OsStr::new(backend),
                    OsStr::new("--decoy"),
                    OsStr::new("--app-id"),
                    OsStr::new(UNKNOWN_POPUP_APP_ID),
                    OsStr::new("--title"),
                    OsStr::new(UNKNOWN_POPUP_TITLE),
                    OsStr::new("--size"),
                    OsStr::new(&size_arg),
                    OsStr::new("--log"),
                    popup_log_path.as_os_str(),
                    OsStr::new("--barrier-sock"),
                    popup_sock.as_os_str(),
                ];
                if desktop.session == DisplayServer::X11 {
                    pargs.extend([OsStr::new("--always-on-top"), OsStr::new("--position"), OsStr::new(&pos_arg)]);
                } else {
                    pargs.extend([OsStr::new("--redraw-ms"), OsStr::new("50")]);
                }
                let ppid = supervisor.start("opendyv-lab-unknown-pos-popup", context.lab_bin, pargs)?;
                popup_pid = Some(ppid);
                popup_log.wait(supervisor, wait, "positive-control popup presented", |ev| {
                    matches!(ev, Event::Presented { .. })
                })?;
                let bounds = place_and_focus_window(
                    desktop,
                    supervisor,
                    wait,
                    ppid as u32,
                    Some(fiducial_pid as u32),
                    UNKNOWN_POPUP_APP_ID,
                    UNKNOWN_POPUP_TITLE,
                    POS1_ORIGIN,
                    POS1_SIZE,
                    2,
                )?;
                stack_window_above_fiducial_on_x11(desktop, supervisor, wait, ppid as u32, fiducial_pid as u32)?;
                desktop.verify_screen_shows_magenta(supervisor, wait, screen, bounds, "unknown-pos")?;

                supervisor.wait_for(wait, "unmasked popup to decode magenta", |_, _| {
                    let seen = peer.observation();
                    let Some(video) = seen.video.first() else { return Ok(None) };
                    ensure!(video.error_count == 0, "positive control video error: {:?}", video.errors);
                    Ok((detected_rgb.load(Ordering::Acquire) >= MIN_POSITIVE_MAGENTA_RGB
                        && detected_yuv.load(Ordering::Acquire) >= MIN_POSITIVE_MAGENTA_YUV
                        && rejected.load(Ordering::Acquire))
                    .then_some(()))
                })?;

                let mut wire = WireSession::new(runtime, peer, wait);
                let (cx, cy) = decoy_interior_point(bounds);
                let mut click = CommandBody::empty(CommandKind::Click);
                click.button = Some("left".into());
                click.x = Some(f64::from(cx));
                click.y = Some(f64::from(cy));
                wire.send_one(supervisor, "unknown-pos-click", click, ExpectedResult::Succeeded)?;
                popup_log.wait(supervisor, wait, "positive-control click in popup log", |ev| {
                    matches!(ev, Event::Button { button: Button::Left, pressed: true, .. })
                })?;

                let until = deadline(wait)?;
                let child = supervisor.expect_daemon_exit(pid)?;
                wire.send_stop("stop-unknown-pos")?;
                supervisor.finish_expected_daemon(child, until)?;
                expect_closed(supervisor, peer, pid, until)?;
                assert_video_drained_clean(&peer.observation(), 1, (WIDTH, HEIGHT))?;
                after_exit(supervisor, until)?;
                Ok(())
            });
            if let Some(ppid) = popup_pid {
                let kill = supervisor.kill_daemon(ppid, deadline(wait)?);
                pos_res?;
                kill?;
            } else {
                pos_res?;
            }
            (context.say)(&format!(
                "privacy unknown-window positive control ({backend}): unmasked mid-session popup decoded {} magenta RGB / {} YUV samples and received click",
                detected_rgb.load(Ordering::Acquire),
                detected_yuv.load(Ordering::Acquire)
            ));
        }

        // Protected runs at native 1280x720 and downscaled --max-width 640 (640x360).
        for (max_width, expected_dims, scale_name) in
            [(WIDTH, (WIDTH, HEIGHT), "native"), (640, (640, 360), "downscaled")]
        {
            let tag = format!("{backend}-{scale_name}");
            let cfg_dir = make_empty_config_dir(supervisor.dir(), &format!("privacy-unknown-{tag}-cfg"))?;
            // Keep app_policy_mode as "denylist" with an Allow rule for the fiducial base window so
            // --mask-unknown-windows specifically triggers ProtectionReason::UnknownWindow on the
            // fresh popup while keeping the fiducial base window visible and interactive.
            write_preferences(
                &cfg_dir,
                &json!({
                    "schema": 1,
                    "active_profile": "Default",
                    "profiles": {
                        "Default": {
                            "app_policy_mode": "denylist",
                            "app_rules": [
                                {
                                    "id": "allow-base-app-id",
                                    "label": "Fiducial base",
                                    "mode": "allow",
                                    "match": { "app_id": UNKNOWN_BASE_APP_ID }
                                },
                                {
                                    "id": "allow-base-wm-class",
                                    "label": "Fiducial base",
                                    "mode": "allow",
                                    "match": { "wm_class": UNKNOWN_BASE_APP_ID }
                                }
                            ]
                        }
                    }
                }),
            )?;

            let guard = ProtectedVideoGuard::new(expected_dims);
            let peer = MockPeer::inspecting_frames(guard.inspector());

            let popup_log_path = supervisor.dir().join(format!("privacy-unknown-popup-{tag}.jsonl"));
            let popup_sock = supervisor.dir().join(format!("privacy-unknown-popup-{tag}.sock"));
            let mut popup_log = LogTail::new(&popup_log_path);
            let mut popup_pid: Option<i32> = None;

            let scale_res = with_mock(wait, peer, None, |runtime, server, peer, token| {
                let base = server.backend_base_url();
                let mw_arg = max_width.to_string();
                let name = format!("opendyv-unknown-{tag}");
                let pid = supervisor.start_with(
                    &name,
                    context.app_bin,
                    [
                        "run",
                        "--no-audio",
                        "--no-ice-servers",
                        "--backend-url",
                        &base,
                        "--mask-unknown-windows",
                        "--max-width",
                        &mw_arg,
                    ],
                    &[("OPENDYV_ACCESS_TOKEN", token), ("OPENDYV_CONFIG_DIR", cfg_dir.to_str().context("cfg")?)],
                    None,
                )?;
                supervisor.wait_for(wait, "mask-unknown-windows DataChannel", |_, _| {
                    Ok(peer.observation().channel_opened.then_some(()))
                })?;
                check_requests(server, 0, &[(TBO_PRIMARY_PATH, 200), (SIGNALING_PATH, 200)])?;

                // Before the popup appears, the allowed fiducial window is fully visible and clickable.
                verify_full_fiducial_frame(supervisor, context, peer, expected_dims, &format!("unknown-{tag}-before"))?;
                let mut wire = WireSession::new(runtime, peer, wait);
                desktop.drain_log(
                    supervisor,
                    &mut fiducial_log,
                    &fiducial_sock,
                    wait,
                    "unknown pre-click",
                    sync_extra,
                )?;
                verify_exposed_click(
                    supervisor,
                    &mut wire,
                    &mut fiducial_log,
                    wait,
                    &format!("unknown-{tag}-pre-click"),
                    EXPOSED_CELL_A,
                    expected_dims,
                )?;

                // Spawn the fresh bright-magenta popup mid-session while streaming.
                let size_arg = format!("{}x{}", POS1_SIZE.0, POS1_SIZE.1);
                let pos_arg = format!("{},{}", POS1_ORIGIN.0, POS1_ORIGIN.1);
                let mut pargs = vec![
                    OsStr::new("--backend"),
                    OsStr::new(backend),
                    OsStr::new("--decoy"),
                    OsStr::new("--app-id"),
                    OsStr::new(UNKNOWN_POPUP_APP_ID),
                    OsStr::new("--title"),
                    OsStr::new(UNKNOWN_POPUP_TITLE),
                    OsStr::new("--size"),
                    OsStr::new(&size_arg),
                    OsStr::new("--log"),
                    popup_log_path.as_os_str(),
                    OsStr::new("--barrier-sock"),
                    popup_sock.as_os_str(),
                ];
                if desktop.session == DisplayServer::X11 {
                    pargs.extend([OsStr::new("--always-on-top"), OsStr::new("--position"), OsStr::new(&pos_arg)]);
                } else {
                    pargs.extend([OsStr::new("--redraw-ms"), OsStr::new("50")]);
                }
                let ppid = supervisor.start(&format!("opendyv-lab-unknown-popup-{tag}"), context.lab_bin, pargs)?;
                popup_pid = Some(ppid);
                popup_log.wait(supervisor, wait, "fresh unknown popup presented", |ev| {
                    matches!(ev, Event::Presented { .. })
                })?;
                let bounds = place_and_focus_window(
                    desktop,
                    supervisor,
                    wait,
                    ppid as u32,
                    Some(fiducial_pid as u32),
                    UNKNOWN_POPUP_APP_ID,
                    UNKNOWN_POPUP_TITLE,
                    POS1_ORIGIN,
                    POS1_SIZE,
                    2,
                )?;
                stack_window_above_fiducial_on_x11(desktop, supervisor, wait, ppid as u32, fiducial_pid as u32)?;
                desktop.verify_screen_shows_magenta(supervisor, wait, screen, bounds, &format!("unknown-{tag}"))?;
                // Drain winit's initial startup Modifiers(empty) snapshot so adversarial assertions
                // prove zero synthetic events reach the popup.
                let startup_events = desktop.drain_log(
                    supervisor,
                    &mut popup_log,
                    &popup_sock,
                    wait,
                    &format!("unknown popup startup drain ({tag})"),
                    sync_extra,
                )?;
                ensure!(
                    startup_events
                        .iter()
                        .all(|ev| matches!(ev, Event::Modifiers(m) if !m.shift && !m.ctrl && !m.alt && !m.super_key)),
                    "unexpected non-empty startup events in unknown popup log: {startup_events:?}"
                );

                let frame_after_spawn = peer.observation().video.first().map_or(0, |v| v.frames);
                wait_for_new_frames(
                    supervisor,
                    wait,
                    peer,
                    frame_after_spawn,
                    MIN_PROTECTED_FRAMES_PER_SCALE,
                    &format!("masked frames after fresh popup ({tag})"),
                )?;

                if desktop.session == DisplayServer::X11 {
                    verify_exposed_fiducial_cells(
                        supervisor,
                        context,
                        peer,
                        expected_dims,
                        bounds,
                        &format!("unknown-{tag}"),
                    )?;
                    let label_boxes = labeled_boxes_for_rect(bounds, expected_dims, "New window");
                    let scaled_region = scale_rect_to_frame(bounds, expected_dims);
                    wait_frame(supervisor, context, peer, &format!("unknown popup masked opaque ({tag})"), &|frame| {
                        Ok(match assert_region_masked_opaque(frame, scaled_region, &label_boxes) {
                            Ok(()) => Ok(format!("unknown-{tag}: popup rect masked opaque")),
                            Err(err) => Err(err.to_string()),
                        })
                    })?;
                } else {
                    let boxes = sway_labeled_boxes(expected_dims, bounds, "New window");
                    verify_sway_output_masked(
                        supervisor,
                        context,
                        peer,
                        expected_dims,
                        &boxes,
                        &format!("unknown-{tag}"),
                    )?;
                }

                // Adversarial input targeting the unknown popup must be rejected without reaching the popup log.
                let (cx, cy) = decoy_interior_point(bounds);
                let (cx_w, cy_w) = desktop_to_wire((f64::from(cx), f64::from(cy)), expected_dims);
                let (ox_w, oy_w) = desktop_to_wire(EXPOSED_CELL_A, expected_dims);
                let mut click = CommandBody::empty(CommandKind::Click);
                click.button = Some("left".into());
                click.x = Some(cx_w);
                click.y = Some(cy_w);
                let mut dbl = click.clone();
                dbl.action = Some("double".into());
                let mut drag = CommandBody::empty(CommandKind::Drag);
                drag.button = Some("left".into());
                drag.from = Some(CommandPoint { x: ox_w, y: oy_w });
                drag.to = Some(CommandPoint { x: cx_w, y: cy_w });
                let mut scroll = CommandBody::empty(CommandKind::Scroll);
                scroll.dy = Some(-120.0);
                scroll.dx = Some(0.0);

                let allowed_codes: &[&str] = if desktop.session == DisplayServer::X11 {
                    &["unknown_window"]
                } else {
                    &["unknown_window", "denied_app", "masked_region"]
                };
                for (cid, cmd) in [
                    (format!("unk-{tag}-click"), click),
                    (format!("unk-{tag}-dbl"), dbl),
                    (format!("unk-{tag}-drag"), drag),
                    (format!("unk-{tag}-hotkey"), parse_dsl_line("hotkey ctrl+a")?),
                    (format!("unk-{tag}-text"), parse_dsl_line("type unknown-popup-probe")?),
                ] {
                    wire.send_one(supervisor, &cid, cmd, ExpectedResult::Blocked(allowed_codes))?;
                }
                desktop.assert_no_events(
                    supervisor,
                    &mut popup_log,
                    &popup_sock,
                    wait,
                    &format!("unknown popup adversarial ({tag})"),
                    sync_extra,
                )?;

                // Also verify in-place scroll with cursor parked inside the unknown popup is blocked.
                desktop.park_cursor(supervisor, wait, (cx, cy))?;
                let park_events = desktop.drain_log(
                    supervisor,
                    &mut popup_log,
                    &popup_sock,
                    wait,
                    &format!("unknown popup park cursor ({tag})"),
                    sync_extra,
                )?;
                ensure!(
                    park_events.iter().all(|ev| matches!(ev, Event::Enter { .. } | Event::Motion { .. })),
                    "unexpected non-motion events during cursor park: {park_events:?}"
                );
                let scroll_codes: &[&str] = if desktop.session == DisplayServer::X11 {
                    &["unknown_window"]
                } else {
                    &["unknown_window", "denied_app", "masked_region", "pointer_unknown"]
                };
                wire.send_one(supervisor, &format!("unk-{tag}-scroll"), scroll, ExpectedResult::Blocked(scroll_codes))?;
                desktop.assert_no_events(
                    supervisor,
                    &mut popup_log,
                    &popup_sock,
                    wait,
                    &format!("unknown popup scroll ({tag})"),
                    sync_extra,
                )?;

                if desktop.session == DisplayServer::X11 {
                    desktop.drain_log(
                        supervisor,
                        &mut fiducial_log,
                        &fiducial_sock,
                        wait,
                        "unknown exposed post-popup pre-drain",
                        sync_extra,
                    )?;
                    verify_exposed_click(
                        supervisor,
                        &mut wire,
                        &mut fiducial_log,
                        wait,
                        &format!("unknown-{tag}-exposed-while-masked"),
                        EXPOSED_CELL_A,
                        expected_dims,
                    )?;
                }

                let until = deadline(wait)?;
                let child = supervisor.expect_daemon_exit(pid)?;
                wire.send_stop(&format!("stop-unknown-{tag}"))?;
                supervisor.finish_expected_daemon(child, until)?;
                expect_closed(supervisor, peer, pid, until)?;

                let seen = peer.observation();
                let total_frames = guard.verify_drained(&seen, MIN_PROTECTED_FRAMES_PER_SCALE)?;
                let log_text = fs::read_to_string(supervisor.dir().join("logs").join(format!("{name}.log")))?;
                verify_no_secret_in_output(&seen, &log_text, &[UNKNOWN_POPUP_TITLE], token)?;
                after_exit(supervisor, until)?;
                desktop.assert_no_events(
                    supervisor,
                    &mut popup_log,
                    &popup_sock,
                    wait,
                    &format!("unknown popup after shutdown ({tag})"),
                    sync_extra,
                )?;
                Ok(total_frames)
            });

            if let Some(ppid) = popup_pid {
                let kill = supervisor.kill_daemon(ppid, deadline(wait)?);
                let total_frames = scale_res?;
                kill?;
                (context.say)(&format!(
                    "privacy mask-unknown-windows ({tag}): {total_frames} decoded frames checked from frame 1 through drain (0 magenta RGB/YUV from first visible popup frame), 6 adversarial commands blocked, 0 popup input events"
                ));
            } else {
                scale_res?;
            }
        }
        Ok(())
    })();

    let kill_fiducial = supervisor.kill_daemon(fiducial_pid, deadline(wait)?);
    result?;
    kill_fiducial?;
    Ok(())
}

/// 1.5c (part 1): `--deny-hotkeys`, including direct `hotkey`, `hold` + `press` chord synthesis,
/// and `hold` + `text` chord synthesis, plus allowed positive controls.
fn verify_deny_hotkeys(
    supervisor: &mut Supervisor,
    context: &Context,
    desktop: &mut Desktop<'_>,
    sync_extra: &mut dyn FnMut(&mut Supervisor) -> Result<()>,
    after_exit: &mut dyn FnMut(&mut Supervisor, Instant) -> Result<()>,
) -> Result<()> {
    let wait = context.timeout;
    let backend = desktop.backend_arg();
    let cfg_dir = make_empty_config_dir(supervisor.dir(), &format!("privacy-hotkeys-{backend}-cfg"))?;
    let (fiducial_pid, mut fiducial_log, fiducial_sock) =
        spawn_fiducial_window(desktop, supervisor, context, "hotkeys", "opendyv-hotkey-target", "Hotkey Target")?;

    let result = with_mock(wait, MockPeer::new(), None, |runtime, server, peer, token| {
        let base = server.backend_base_url();
        let name = format!("opendyv-deny-hotkeys-{backend}");
        let pid = supervisor.start_with(
            &name,
            context.app_bin,
            ["run", "--no-audio", "--no-ice-servers", "--backend-url", &base, "--deny-hotkeys", "ctrl+shift+k,ctrl+q"],
            &[("OPENDYV_ACCESS_TOKEN", token), ("OPENDYV_CONFIG_DIR", cfg_dir.to_str().context("cfg")?)],
            None,
        )?;
        supervisor
            .wait_for(wait, "deny-hotkeys DataChannel", |_, _| Ok(peer.observation().channel_opened.then_some(())))?;
        check_requests(server, 0, &[(TBO_PRIMARY_PATH, 200), (SIGNALING_PATH, 200)])?;
        verify_full_fiducial_frame(supervisor, context, peer, (WIDTH, HEIGHT), &format!("hotkeys-{backend}"))?;

        let mut wire = WireSession::new(runtime, peer, wait);
        // Click to guarantee keyboard focus on the target window, then drain the click events.
        verify_exposed_click(
            supervisor,
            &mut wire,
            &mut fiducial_log,
            wait,
            "hk-focus",
            EXPOSED_CELL_A,
            (WIDTH, HEIGHT),
        )?;
        desktop.drain_log(supervisor, &mut fiducial_log, &fiducial_sock, wait, "hk pre-drain", sync_extra)?;

        // Direct denied hotkeys must fail with `denied_hotkey` and deliver zero key events.
        wire.send_one(
            supervisor,
            "hk-direct-csk",
            parse_dsl_line("hotkey ctrl+shift+k")?,
            ExpectedResult::Blocked(&["denied_hotkey"]),
        )?;
        wire.send_one(
            supervisor,
            "hk-direct-cq",
            parse_dsl_line("hotkey ctrl+q")?,
            ExpectedResult::Blocked(&["denied_hotkey"]),
        )?;
        desktop.assert_no_events(
            supervisor,
            &mut fiducial_log,
            &fiducial_sock,
            wait,
            "hk direct denied",
            sync_extra,
        )?;

        // Positive control: an allowed hotkey (`ctrl+a`) succeeds and reaches the lab log.
        wire.send_one(supervisor, "hk-allow-ca", parse_dsl_line("hotkey ctrl+a")?, ExpectedResult::Succeeded)?;
        let allowed_events =
            desktop.drain_log(supervisor, &mut fiducial_log, &fiducial_sock, wait, "hk allow ctrl+a", sync_extra)?;
        ensure!(
            allowed_events.iter().any(|ev| matches!(ev, Event::Key { code, pressed: true, .. } if code == "KeyA")),
            "allowed hotkey ctrl+a did not deliver KeyA: {allowed_events:?}"
        );

        // `hold` + `press` synthesis: holding ctrl + shift then pressing k synthesizes ctrl+shift+k.
        wire.send_one(supervisor, "hk-hold-ctrl", parse_dsl_line("hold ctrl")?, ExpectedResult::Succeeded)?;
        wire.send_one(supervisor, "hk-hold-shift", parse_dsl_line("hold shift")?, ExpectedResult::Succeeded)?;
        let hold_events =
            desktop.drain_log(supervisor, &mut fiducial_log, &fiducial_sock, wait, "hk hold ctrl+shift", sync_extra)?;
        ensure!(
            hold_events.iter().any(|ev| matches!(ev, Event::Key { code, pressed: true, .. } if code == "ControlLeft"))
                && hold_events
                    .iter()
                    .any(|ev| matches!(ev, Event::Key { code, pressed: true, .. } if code == "ShiftLeft")),
            "expected ControlLeft and ShiftLeft presses in lab log: {hold_events:?}"
        );

        wire.send_one(
            supervisor,
            "hk-synth-k",
            parse_dsl_line("press k")?,
            ExpectedResult::Blocked(&["denied_hotkey"]),
        )?;
        // Privacy refusal while keys are held must release every held modifier without emitting KeyK.
        let assert_modifiers_released =
            |events: &[Event], expected_codes: &[&str], denied_code: &str, what: &str| -> Result<()> {
                ensure!(
                    !events.iter().any(|ev| matches!(ev, Event::Key { code, .. } if code == denied_code)),
                    "{what}: denied chord leaked {denied_code}: {events:?}"
                );
                ensure!(
                    events.iter().all(|ev| matches!(ev, Event::Key { pressed: false, .. } | Event::Modifiers(_))),
                    "{what}: unexpected non-release event on denied chord: {events:?}"
                );
                for &expected in expected_codes {
                    ensure!(
                        events
                            .iter()
                            .any(|ev| matches!(ev, Event::Key { code, pressed: false, .. } if code == expected)),
                        "{what}: expected release of held modifier {expected}, got {events:?}"
                    );
                }
                let final_mods = events
                    .iter()
                    .rev()
                    .find_map(|ev| match ev {
                        Event::Modifiers(m) => Some(*m),
                        _ => None,
                    })
                    .with_context(|| format!("{what}: missing final Modifiers clear event in {events:?}"))?;
                ensure!(
                    !final_mods.shift && !final_mods.ctrl && !final_mods.alt && !final_mods.super_key,
                    "{what}: modifiers remained held after refusal: {final_mods:?} ({events:?})"
                );
                Ok(())
            };

        let synth_k_events = desktop.drain_log(
            supervisor,
            &mut fiducial_log,
            &fiducial_sock,
            wait,
            "hk synth ctrl+shift+k",
            sync_extra,
        )?;
        assert_modifiers_released(&synth_k_events, &["ControlLeft", "ShiftLeft"], "KeyK", "ctrl+shift+k")?;

        // Re-hold ctrl -> `press q` must synthesize denied `ctrl+q` and release ctrl without emitting KeyQ.
        wire.send_one(supervisor, "hk-hold-ctrl-2", parse_dsl_line("hold ctrl")?, ExpectedResult::Succeeded)?;
        desktop.drain_log(supervisor, &mut fiducial_log, &fiducial_sock, wait, "hk hold ctrl 2", sync_extra)?;
        wire.send_one(
            supervisor,
            "hk-synth-q",
            parse_dsl_line("press q")?,
            ExpectedResult::Blocked(&["denied_hotkey"]),
        )?;
        let synth_q_events =
            desktop.drain_log(supervisor, &mut fiducial_log, &fiducial_sock, wait, "hk synth ctrl+q", sync_extra)?;
        assert_modifiers_released(&synth_q_events, &["ControlLeft"], "KeyQ", "ctrl+q")?;

        // Re-hold ctrl -> `type q` must synthesize denied `ctrl+q` via text without emitting KeyQ.
        wire.send_one(supervisor, "hk-hold-ctrl-3", parse_dsl_line("hold ctrl")?, ExpectedResult::Succeeded)?;
        desktop.drain_log(supervisor, &mut fiducial_log, &fiducial_sock, wait, "hk hold ctrl 3", sync_extra)?;
        wire.send_one(
            supervisor,
            "hk-synth-text-q",
            parse_dsl_line("type q")?,
            ExpectedResult::Blocked(&["denied_hotkey"]),
        )?;
        let synth_text_q_events = desktop.drain_log(
            supervisor,
            &mut fiducial_log,
            &fiducial_sock,
            wait,
            "hk synth text ctrl+q",
            sync_extra,
        )?;
        assert_modifiers_released(&synth_text_q_events, &["ControlLeft"], "KeyQ", "text ctrl+q")?;

        // Positive control with held ctrl: `press b` (`ctrl+b`, not denied) must succeed.
        wire.send_one(supervisor, "hk-hold-ctrl-4", parse_dsl_line("hold ctrl")?, ExpectedResult::Succeeded)?;
        wire.send_one(supervisor, "hk-synth-allow-b", parse_dsl_line("press b")?, ExpectedResult::Succeeded)?;
        wire.send_one(supervisor, "hk-rel-ctrl", parse_dsl_line("release")?, ExpectedResult::Succeeded)?;
        let tail_events = desktop.drain_log(
            supervisor,
            &mut fiducial_log,
            &fiducial_sock,
            wait,
            "hk allow ctrl+b + release",
            sync_extra,
        )?;
        ensure!(
            tail_events.iter().any(|ev| matches!(ev, Event::Key { code, pressed: true, .. } if code == "KeyB")),
            "allowed held chord ctrl+b did not deliver KeyB: {tail_events:?}"
        );
        ensure!(
            !tail_events.iter().any(|ev| matches!(ev, Event::Key { code, .. } if code == "KeyK" || code == "KeyQ")),
            "denied key K or Q leaked into lab log: {tail_events:?}"
        );

        let until = deadline(wait)?;
        let child = supervisor.expect_daemon_exit(pid)?;
        wire.send_stop("stop-hotkeys")?;
        supervisor.finish_expected_daemon(child, until)?;
        expect_closed(supervisor, peer, pid, until)?;
        let seen = peer.observation();
        let log_text = fs::read_to_string(supervisor.dir().join("logs").join(format!("{name}.log")))?;
        verify_no_secret_in_output(&seen, &log_text, &["Hotkey Target"], token)?;
        after_exit(supervisor, until)?;
        Ok(())
    });

    let kill = supervisor.kill_daemon(fiducial_pid, deadline(wait)?);
    result?;
    kill?;
    (context.say)(&format!(
        "privacy deny-hotkeys ({backend}): direct hotkeys, hold+press (ctrl+shift+k, ctrl+q), and hold+text synthesis rejected with denied_hotkey (0 denied keys in lab log); allowed ctrl+a and hold+press ctrl+b delivered"
    ));
    Ok(())
}

struct SideBySideWindows {
    left_pid: i32,
    left_log: LogTail,
    left_sock: PathBuf,
    left_center: (f64, f64),
    right_pid: i32,
    right_log: LogTail,
    right_sock: PathBuf,
    right_center: (f64, f64),
}

#[allow(clippy::too_many_arguments)]
fn launch_side_by_side_windows(
    desktop: &Desktop<'_>,
    supervisor: &mut Supervisor,
    context: &Context,
    tag: &str,
    left_app_id: &str,
    left_title: &str,
    right_app_id: &str,
    right_title: &str,
) -> Result<SideBySideWindows> {
    let wait = context.timeout;
    let backend = desktop.backend_arg();
    let half_w = WIDTH / 2;
    let spawn_half = |supervisor: &mut Supervisor,
                      side: &str,
                      app_id: &str,
                      title: &str,
                      origin: (i32, i32)|
     -> Result<(i32, LogTail, PathBuf, Rect)> {
        let log_path = supervisor.dir().join(format!("privacy-ctrl-{tag}-{side}.jsonl"));
        let sock_path = supervisor.dir().join(format!("privacy-ctrl-{tag}-{side}.sock"));
        let mut log = LogTail::new(&log_path);
        let size_arg = format!("{half_w}x{HEIGHT}");
        let pos_arg = format!("{},{}", origin.0, origin.1);
        let mut args = vec![
            OsStr::new("--backend"),
            OsStr::new(backend),
            OsStr::new("--windowed"),
            OsStr::new("--undecorated"),
            OsStr::new("--app-id"),
            OsStr::new(app_id),
            OsStr::new("--title"),
            OsStr::new(title),
            OsStr::new("--size"),
            OsStr::new(&size_arg),
            OsStr::new("--log"),
            log_path.as_os_str(),
            OsStr::new("--barrier-sock"),
            sock_path.as_os_str(),
        ];
        if desktop.session == DisplayServer::X11 {
            args.extend([OsStr::new("--position"), OsStr::new(&pos_arg)]);
        } else {
            // Map side-by-side windows floating from the start so Sway never tiles them to full
            // output width and races an initial 1280x720 configure commit against `place_and_focus_window`.
            desktop.swaymsg(
                supervisor,
                wait,
                &format!(
                    r#"for_window [app_id="^{app_id}$"] "floating enable, border none, move position {} {}""#,
                    origin.0, origin.1
                ),
            )?;
            args.extend([OsStr::new("--redraw-ms"), OsStr::new("50")]);
        }
        let pid = supervisor.start(&format!("opendyv-lab-{tag}-{side}"), context.lab_bin, args)?;
        log.wait(supervisor, wait, &format!("{side} window presented"), |ev| matches!(ev, Event::Presented { .. }))?;
        let bounds = place_and_focus_window(
            desktop,
            supervisor,
            wait,
            pid as u32,
            None,
            app_id,
            title,
            origin,
            (half_w, HEIGHT),
            0,
        )?;
        Ok((pid, log, sock_path, bounds))
    };

    let (left_pid, left_log, left_sock, left_bounds) = spawn_half(supervisor, "left", left_app_id, left_title, (0, 0))?;
    let right_res = spawn_half(supervisor, "right", right_app_id, right_title, (half_w as i32, 0));
    let (right_pid, right_log, right_sock, right_bounds) = match right_res {
        Ok(tuple) => tuple,
        Err(err) => {
            let _ = supervisor.kill_daemon(left_pid, deadline(wait)?);
            return Err(err);
        }
    };
    let center = |r: Rect| (f64::from(r.0) + f64::from(r.2) / 2.0, f64::from(r.1) + f64::from(r.3) / 2.0);
    Ok(SideBySideWindows {
        left_pid,
        left_log,
        left_sock,
        left_center: center(left_bounds),
        right_pid,
        right_log,
        right_sock,
        right_center: center(right_bounds),
    })
}

fn click_at((x, y): (f64, f64)) -> CommandBody {
    let mut cmd = CommandBody::empty(CommandKind::Click);
    cmd.button = Some("left".into());
    cmd.x = Some(x);
    cmd.y = Some(y);
    cmd
}

/// 1.5c (part 2): `--confirm-on-app-switch` rejects locally without a server `confirm` when
/// non-interactive, and prompts/denies/approves locally on a real PTY without any server `confirm`.
fn verify_confirm_on_app_switch(
    supervisor: &mut Supervisor,
    context: &Context,
    desktop: &mut Desktop<'_>,
    sync_extra: &mut dyn FnMut(&mut Supervisor) -> Result<()>,
    after_exit: &mut dyn FnMut(&mut Supervisor, Instant) -> Result<()>,
) -> Result<()> {
    let wait = context.timeout;
    let backend = desktop.backend_arg();
    let cfg_dir = make_empty_config_dir(supervisor.dir(), &format!("privacy-appswitch-{backend}-cfg"))?;
    let mut wins = launch_side_by_side_windows(
        desktop,
        supervisor,
        context,
        "appswitch",
        APP_ALPHA_ID,
        APP_ALPHA_TITLE,
        APP_BETA_ID,
        APP_BETA_TITLE,
    )?;

    let result = (|| -> Result<()> {
        // Sub-test A: Non-interactive stdin -> rejects app switch locally with `confirmation_unavailable`.
        with_mock(wait, MockPeer::new(), None, |runtime, server, peer, token| {
            let base = server.backend_base_url();
            let name = format!("opendyv-appswitch-nonint-{backend}");
            let pid = supervisor.start_with(
                &name,
                context.app_bin,
                ["run", "--no-audio", "--no-ice-servers", "--backend-url", &base, "--confirm-on-app-switch"],
                &[("OPENDYV_ACCESS_TOKEN", token), ("OPENDYV_CONFIG_DIR", cfg_dir.to_str().context("cfg")?)],
                None,
            )?;
            supervisor.wait_for(wait, "app-switch non-interactive DataChannel", |_, _| {
                Ok(peer.observation().channel_opened.then_some(()))
            })?;

            let mut wire = WireSession::new(runtime, peer, wait);
            desktop.drain_log(supervisor, &mut wins.left_log, &wins.left_sock, wait, "alpha pre-drain", sync_extra)?;
            desktop.drain_log(supervisor, &mut wins.right_log, &wins.right_sock, wait, "beta pre-drain", sync_extra)?;

            // First app reached (alpha): no switch yet -> succeeds.
            wire.send_one(supervisor, "as-ni-alpha-1", click_at(wins.left_center), ExpectedResult::Succeeded)?;
            wins.left_log.wait(supervisor, wait, "alpha click 1", |ev| {
                matches!(ev, Event::Button { button: Button::Left, pressed: true, .. })
            })?;
            // Same app (alpha): no switch -> succeeds.
            wire.send_one(supervisor, "as-ni-alpha-2", click_at(wins.left_center), ExpectedResult::Succeeded)?;
            wins.left_log.wait(supervisor, wait, "alpha click 2", |ev| {
                matches!(ev, Event::Button { button: Button::Left, pressed: true, .. })
            })?;
            desktop.drain_log(
                supervisor,
                &mut wins.right_log,
                &wins.right_sock,
                wait,
                "beta before switch",
                sync_extra,
            )?;

            // Switching to beta without interactive stdin (and without any server `confirm`) must fail closed.
            wire.send_one(
                supervisor,
                "as-ni-beta-blocked",
                click_at(wins.right_center),
                ExpectedResult::Blocked(&["confirmation_unavailable"]),
            )?;
            desktop.assert_no_events(
                supervisor,
                &mut wins.right_log,
                &wins.right_sock,
                wait,
                "beta blocked non-interactive",
                sync_extra,
            )?;

            let until = deadline(wait)?;
            let child = supervisor.expect_daemon_exit(pid)?;
            wire.send_stop("stop-as-nonint")?;
            supervisor.finish_expected_daemon(child, until)?;
            expect_closed(supervisor, peer, pid, until)?;
            let log_text = fs::read_to_string(supervisor.dir().join("logs").join(format!("{name}.log")))?;
            verify_no_secret_in_output(&peer.observation(), &log_text, &[APP_ALPHA_TITLE, APP_BETA_TITLE], token)?;
            after_exit(supervisor, until)?;
            Ok(())
        })?;

        // Sub-test B: Interactive PTY -> prompts locally (`[privacy #<code>]`), denies on `n`,
        // approves on `y <code>`, and delivers click to beta only after local approval.
        with_mock(wait, MockPeer::new(), None, |runtime, server, peer, token| {
            let base = server.backend_base_url();
            let name = format!("opendyv-appswitch-pty-{backend}");
            let (pid, mut pty) = supervisor.start_terminal(
                &name,
                context.app_bin,
                &["run", "--no-audio", "--no-ice-servers", "--backend-url", &base, "--confirm-on-app-switch"],
                &[("OPENDYV_ACCESS_TOKEN", token), ("OPENDYV_CONFIG_DIR", cfg_dir.to_str().context("cfg")?)],
            )?;
            supervisor.wait_for(wait, "app-switch PTY DataChannel", |_, _| {
                Ok(peer.observation().channel_opened.then_some(()))
            })?;

            let mut pty_buf = String::new();
            let mut pty_cursor = 0usize;
            let mut wire = WireSession::new(runtime, peer, wait);
            desktop.drain_log(
                supervisor,
                &mut wins.left_log,
                &wins.left_sock,
                wait,
                "alpha pty pre-drain",
                sync_extra,
            )?;
            desktop.drain_log(
                supervisor,
                &mut wins.right_log,
                &wins.right_sock,
                wait,
                "beta pty pre-drain",
                sync_extra,
            )?;

            // Reach alpha first (no prompt).
            wire.send_one(supervisor, "as-pty-alpha", click_at(wins.left_center), ExpectedResult::Succeeded)?;
            wins.left_log.wait(supervisor, wait, "alpha pty click", |ev| {
                matches!(ev, Event::Button { button: Button::Left, pressed: true, .. })
            })?;
            desktop.drain_log(
                supervisor,
                &mut wins.right_log,
                &wins.right_sock,
                wait,
                "beta before pty switch",
                sync_extra,
            )?;

            // Switch to beta -> local PTY prompt -> reply 'n' -> confirmation_denied, 0 events in beta.
            let deny_start = wire.send_async("as-pty-beta-deny", click_at(wins.right_center))?;
            let _deny_code = wait_for_privacy_prompt(
                supervisor,
                &mut pty,
                &mut pty_buf,
                &mut pty_cursor,
                "Allow the next action to switch to another app",
                wait,
                "app-switch PTY deny prompt",
            )?;
            write_pty_line(&mut pty, "n\n")?;
            wire.wait_one(
                supervisor,
                "as-pty-beta-deny",
                deny_start,
                ExpectedResult::Blocked(&["confirmation_denied"]),
            )?;
            desktop.assert_no_events(
                supervisor,
                &mut wins.right_log,
                &wins.right_sock,
                wait,
                "beta after local deny",
                sync_extra,
            )?;

            // Switch to beta again -> local PTY prompt -> reply 'y <code>' -> succeeded, click lands in beta!
            let approve_start = wire.send_async("as-pty-beta-approve", click_at(wins.right_center))?;
            let approve_code = wait_for_privacy_prompt(
                supervisor,
                &mut pty,
                &mut pty_buf,
                &mut pty_cursor,
                "Allow the next action to switch to another app",
                wait,
                "app-switch PTY approve prompt",
            )?;
            write_pty_line(&mut pty, &format!("y {approve_code}\n"))?;
            wire.wait_one(supervisor, "as-pty-beta-approve", approve_start, ExpectedResult::Succeeded)?;
            wins.right_log.wait(supervisor, wait, "beta click after local approve", |ev| {
                matches!(ev, Event::Button { button: Button::Left, pressed: true, .. })
            })?;

            // Subsequent click in beta (now current app) must succeed without prompting again.
            wire.send_one(supervisor, "as-pty-beta-same", click_at(wins.right_center), ExpectedResult::Succeeded)?;
            wins.right_log.wait(supervisor, wait, "beta second click", |ev| {
                matches!(ev, Event::Button { button: Button::Left, pressed: true, .. })
            })?;
            read_pty_available(&mut pty, &mut pty_buf)?;
            ensure!(
                parse_privacy_prompt(&pty_buf, pty_cursor).is_none(),
                "unexpected second prompt when staying in app beta: {:?}",
                &pty_buf[pty_cursor..]
            );

            let until = deadline(wait)?;
            let child = supervisor.expect_daemon_exit(pid)?;
            wire.send_stop("stop-as-pty")?;
            supervisor.finish_expected_daemon(child, until)?;
            expect_closed(supervisor, peer, pid, until)?;
            read_pty_available(&mut pty, &mut pty_buf)?;
            let log_text = fs::read_to_string(supervisor.dir().join("logs").join(format!("{name}.log")))?;
            verify_no_secret_in_output(&peer.observation(), &log_text, &[APP_ALPHA_TITLE, APP_BETA_TITLE], token)?;
            ensure!(!pty_buf.contains(token), "PTY output exposed synthetic access token");
            ensure!(
                !pty_buf.contains(APP_ALPHA_TITLE) && !pty_buf.contains(APP_BETA_TITLE),
                "PTY output disclosed window titles"
            );
            after_exit(supervisor, until)?;
            Ok(())
        })?;
        Ok(())
    })();

    let kill_l = supervisor.kill_daemon(wins.left_pid, deadline(wait)?);
    let kill_r = supervisor.kill_daemon(wins.right_pid, deadline(wait)?);
    result?;
    kill_l?;
    kill_r?;
    (context.say)(&format!(
        "privacy confirm-on-app-switch ({backend}): non-interactive rejected with confirmation_unavailable (0 beta events); PTY prompted locally without server confirm, denied on 'n' (0 beta events), approved on 'y <code>' (click delivered to beta)"
    ));
    Ok(())
}

/// 1.5c (part 3): `--confirm-on-terminal-type` rejects typing/Enter/paste into a terminal locally
/// without a server `confirm` when non-interactive, and prompts/denies/approves locally on a PTY.
fn verify_confirm_on_terminal_type(
    supervisor: &mut Supervisor,
    context: &Context,
    desktop: &mut Desktop<'_>,
    sync_extra: &mut dyn FnMut(&mut Supervisor) -> Result<()>,
    after_exit: &mut dyn FnMut(&mut Supervisor, Instant) -> Result<()>,
) -> Result<()> {
    let wait = context.timeout;
    let backend = desktop.backend_arg();
    let cfg_dir = make_empty_config_dir(supervisor.dir(), &format!("privacy-termtype-{backend}-cfg"))?;
    let mut wins = launch_side_by_side_windows(
        desktop,
        supervisor,
        context,
        "termtype",
        NOTES_APP_ID,
        NOTES_TITLE,
        TERMINAL_APP_ID,
        TERMINAL_TITLE,
    )?;

    let result = (|| -> Result<()> {
        // Sub-test A: Non-interactive stdin -> non-terminal typing succeeds, terminal click succeeds,
        // terminal text / Enter / paste rejected locally with `confirmation_unavailable`.
        with_mock(wait, MockPeer::new(), None, |runtime, server, peer, token| {
            let base = server.backend_base_url();
            let name = format!("opendyv-termtype-nonint-{backend}");
            let pid = supervisor.start_with(
                &name,
                context.app_bin,
                ["run", "--no-audio", "--no-ice-servers", "--backend-url", &base, "--confirm-on-terminal-type"],
                &[("OPENDYV_ACCESS_TOKEN", token), ("OPENDYV_CONFIG_DIR", cfg_dir.to_str().context("cfg")?)],
                None,
            )?;
            supervisor.wait_for(wait, "terminal-type non-interactive DataChannel", |_, _| {
                Ok(peer.observation().channel_opened.then_some(()))
            })?;

            let mut wire = WireSession::new(runtime, peer, wait);
            // Positive control: click non-terminal editor and type "ok" -> succeeds.
            wire.send_one(supervisor, "tt-ni-notes-click", click_at(wins.left_center), ExpectedResult::Succeeded)?;
            desktop.drain_log(
                supervisor,
                &mut wins.left_log,
                &wins.left_sock,
                wait,
                "notes click drain",
                sync_extra,
            )?;
            wire.send_one(supervisor, "tt-ni-notes-type", parse_dsl_line("type ok")?, ExpectedResult::Succeeded)?;
            let notes_events =
                desktop.drain_log(supervisor, &mut wins.left_log, &wins.left_sock, wait, "notes typed", sync_extra)?;
            ensure!(
                notes_events.iter().any(|ev| matches!(ev, Event::Key { code, pressed: true, .. } if code == "KeyO"))
                    && notes_events
                        .iter()
                        .any(|ev| matches!(ev, Event::Key { code, pressed: true, .. } if code == "KeyK")),
                "non-terminal typing did not reach notes window: {notes_events:?}"
            );

            // Click into Alacritty terminal to focus it (clicking is not typing -> succeeds).
            wire.send_one(supervisor, "tt-ni-term-click", click_at(wins.right_center), ExpectedResult::Succeeded)?;
            wins.right_log.wait(supervisor, wait, "terminal focus click", |ev| {
                matches!(ev, Event::Button { button: Button::Left, pressed: true, .. })
            })?;
            desktop.drain_log(
                supervisor,
                &mut wins.right_log,
                &wins.right_sock,
                wait,
                "term click drain",
                sync_extra,
            )?;

            // Text, Enter, and Ctrl+V paste into terminal must all fail closed with `confirmation_unavailable`.
            for (cid, dsl) in
                [("tt-ni-type", "type echo-blocked"), ("tt-ni-enter", "press Return"), ("tt-ni-paste", "hotkey ctrl+v")]
            {
                wire.send_one(
                    supervisor,
                    cid,
                    parse_dsl_line(dsl)?,
                    ExpectedResult::Blocked(&["confirmation_unavailable"]),
                )?;
            }
            desktop.assert_no_events(
                supervisor,
                &mut wins.right_log,
                &wins.right_sock,
                wait,
                "terminal blocked non-interactive",
                sync_extra,
            )?;

            let until = deadline(wait)?;
            let child = supervisor.expect_daemon_exit(pid)?;
            wire.send_stop("stop-tt-nonint")?;
            supervisor.finish_expected_daemon(child, until)?;
            expect_closed(supervisor, peer, pid, until)?;
            let log_text = fs::read_to_string(supervisor.dir().join("logs").join(format!("{name}.log")))?;
            verify_no_secret_in_output(&peer.observation(), &log_text, &[NOTES_TITLE, TERMINAL_TITLE], token)?;
            after_exit(supervisor, until)?;
            Ok(())
        })?;

        // Sub-test B: Interactive PTY -> prompts locally without server `confirm`, denies on 'n'
        // (0 keys in terminal log), approves on 'y <code>' (keys actually delivered to terminal log).
        with_mock(wait, MockPeer::new(), None, |runtime, server, peer, token| {
            let base = server.backend_base_url();
            let name = format!("opendyv-termtype-pty-{backend}");
            let (pid, mut pty) = supervisor.start_terminal(
                &name,
                context.app_bin,
                &["run", "--no-audio", "--no-ice-servers", "--backend-url", &base, "--confirm-on-terminal-type"],
                &[("OPENDYV_ACCESS_TOKEN", token), ("OPENDYV_CONFIG_DIR", cfg_dir.to_str().context("cfg")?)],
            )?;
            supervisor.wait_for(wait, "terminal-type PTY DataChannel", |_, _| {
                Ok(peer.observation().channel_opened.then_some(()))
            })?;

            let mut pty_buf = String::new();
            let mut pty_cursor = 0usize;
            let mut wire = WireSession::new(runtime, peer, wait);
            wire.send_one(supervisor, "tt-pty-term-click", click_at(wins.right_center), ExpectedResult::Succeeded)?;
            desktop.drain_log(
                supervisor,
                &mut wins.right_log,
                &wins.right_sock,
                wait,
                "term pty focus drain",
                sync_extra,
            )?;

            let deny_start = wire.send_async("tt-pty-deny", parse_dsl_line("type ls")?)?;
            let _deny_code = wait_for_privacy_prompt(
                supervisor,
                &mut pty,
                &mut pty_buf,
                &mut pty_cursor,
                "Allow the next action to type into a terminal",
                wait,
                "terminal-type PTY deny prompt",
            )?;
            write_pty_line(&mut pty, "n\n")?;
            wire.wait_one(supervisor, "tt-pty-deny", deny_start, ExpectedResult::Blocked(&["confirmation_denied"]))?;
            desktop.assert_no_events(
                supervisor,
                &mut wins.right_log,
                &wins.right_sock,
                wait,
                "terminal after local deny",
                sync_extra,
            )?;

            let approve_start = wire.send_async("tt-pty-approve", parse_dsl_line("type hi")?)?;
            let approve_code = wait_for_privacy_prompt(
                supervisor,
                &mut pty,
                &mut pty_buf,
                &mut pty_cursor,
                "Allow the next action to type into a terminal",
                wait,
                "terminal-type PTY approve prompt",
            )?;
            write_pty_line(&mut pty, &format!("y {approve_code}\n"))?;
            wire.wait_one(supervisor, "tt-pty-approve", approve_start, ExpectedResult::Succeeded)?;
            let typed = desktop.drain_log(
                supervisor,
                &mut wins.right_log,
                &wins.right_sock,
                wait,
                "terminal after local approve",
                sync_extra,
            )?;
            ensure!(
                typed.iter().any(|ev| matches!(ev, Event::Key { code, pressed: true, .. } if code == "KeyH"))
                    && typed.iter().any(|ev| matches!(ev, Event::Key { code, pressed: true, .. } if code == "KeyI")),
                "approved terminal typing did not reach Alacritty lab window: {typed:?}"
            );

            let until = deadline(wait)?;
            let child = supervisor.expect_daemon_exit(pid)?;
            wire.send_stop("stop-tt-pty")?;
            supervisor.finish_expected_daemon(child, until)?;
            expect_closed(supervisor, peer, pid, until)?;
            read_pty_available(&mut pty, &mut pty_buf)?;
            let log_text = fs::read_to_string(supervisor.dir().join("logs").join(format!("{name}.log")))?;
            verify_no_secret_in_output(&peer.observation(), &log_text, &[NOTES_TITLE, TERMINAL_TITLE], token)?;
            ensure!(!pty_buf.contains(token), "PTY output exposed synthetic access token");
            ensure!(
                !pty_buf.contains(NOTES_TITLE) && !pty_buf.contains(TERMINAL_TITLE),
                "PTY output disclosed window titles"
            );
            after_exit(supervisor, until)?;
            Ok(())
        })?;
        Ok(())
    })();

    let kill_l = supervisor.kill_daemon(wins.left_pid, deadline(wait)?);
    let kill_r = supervisor.kill_daemon(wins.right_pid, deadline(wait)?);
    result?;
    kill_l?;
    kill_r?;
    (context.say)(&format!(
        "privacy confirm-on-terminal-type ({backend}): non-terminal typing succeeded; terminal text/Enter/paste rejected non-interactively with confirmation_unavailable (0 terminal keys); PTY prompted locally without server confirm, denied on 'n', approved on 'y <code>' (keys delivered)"
    ));
    Ok(())
}

/// 1.5d: `--mask-self` hides `opendyv gui` on every decoded H.264 frame at both native 1280x720
/// and downscaled `--max-width 640`, with an unmasked positive control proving the launcher UI is
/// visible on both the local desktop and decoded video when `--mask-self` is omitted.
#[allow(clippy::too_many_arguments)]
fn verify_mask_self_gui(
    supervisor: &mut Supervisor,
    context: &Context,
    desktop: &mut Desktop<'_>,
    screen: ScreenCapture,
    close_gui: CloseGui,
) -> Result<()> {
    let wait = context.timeout;
    let backend = desktop.backend_arg();
    if desktop.session == DisplayServer::Wayland {
        desktop.swaymsg(
            supervisor,
            wait,
            r#"for_window [title="^opendyv - Skydive Launcher$"] "floating enable, move position 543 117""#,
        )?;
    }
    let (fiducial_pid, _fiducial_log, _fiducial_sock) =
        spawn_fiducial_window(desktop, supervisor, context, "maskself", "opendyv-maskself-bg", "Mask Self Bg")?;

    let result = (|| -> Result<()> {
        // Positive control: `opendyv gui` without `--mask-self` renders visible UI chrome both on
        // the live desktop and inside decoded H.264 frames (so `assert_region_masked_opaque` fails).
        {
            let cfg_dir = make_empty_config_dir(supervisor.dir(), &format!("privacy-maskself-pos-{backend}"))?;
            let peer = MockPeer::new();
            let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
            let server = runtime
                .block_on(MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }))?;
            let outcome: Result<Rect> = runtime.block_on(async {
                let token = synthetic_token()?;
                let pid = supervisor.start_with(
                    &format!("opendyv-gui-maskself-pos-{backend}"),
                    context.app_bin,
                    [
                        "gui",
                        "--dry-run",
                        "--no-audio",
                        "--no-desktop-overlay",
                        "--no-ice-servers",
                        "--no-discovery",
                        "--signaling-url",
                        &server.signaling_url(),
                        GUI_SELF_PROMPT,
                    ],
                    &[("OPENDYV_ACCESS_TOKEN", &token), ("OPENDYV_CONFIG_DIR", cfg_dir.to_str().context("cfg")?)],
                    None,
                )?;
                supervisor.wait_for(wait, "GUI positive-control prompt", |_, _| {
                    Ok(peer
                        .observation()
                        .received
                        .iter()
                        .any(|ev| matches!(ev, ClientEvent::InputTextAppend { text, .. } if text == GUI_SELF_PROMPT))
                        .then_some(()))
                })?;
                let gui_bounds = supervisor.wait_for(
                    wait,
                    "window tracker to report unmasked opendyv gui bounds",
                    |sup, until| {
                        let probe = probe_windows(sup, until)?;
                        Ok(probe
                            .windows
                            .into_iter()
                            .find(|w| w.pid == Some(pid as u32) && w.is_visible)
                            .map(|w| w.bounds))
                    },
                )?;
                let gui_box = scale_rect_to_frame(gui_bounds, (WIDTH, HEIGHT));
                let label_boxes = labeled_boxes_for_rect(gui_bounds, (WIDTH, HEIGHT), "opendyv");
                let screen_path = supervisor.dir().join(format!("gui-maskself-pos-{backend}.img"));
                supervisor.wait_for(wait, "unmasked GUI visible on local screen", |sup, until| {
                    let frame = screen(sup, until, &screen_path)?;
                    Ok(assert_region_masked_opaque(&frame, gui_box, &label_boxes).is_err().then_some(()))
                })?;
                let pattern = Pattern::new(WIDTH, HEIGHT).expect("1280x720 pattern");
                wait_frame(supervisor, context, &peer, "unmasked opendyv gui visible in decoded H.264", &|frame| {
                    let not_masked = assert_region_masked_opaque(frame, gui_box, &label_boxes).is_err();
                    let not_fiducial = !compare_cells_tolerant(frame, &pattern, H264_CELL_TOLERANCE)?.matches();
                    Ok(verdict(
                        not_masked && not_fiducial,
                        format!(
                            "unmasked gui bounds {gui_bounds:?} visible in decoded H.264 (not_masked={not_masked}, not_fiducial={not_fiducial})"
                        ),
                    ))
                })?;
                let until = deadline(wait)?;
                close_gui(supervisor, pid, until)?;
                let child = supervisor.expect_daemon_exit(pid)?;
                supervisor.finish_expected_daemon(child, until)?;
                expect_closed(supervisor, &peer, pid, until)?;
                assert_video_drained_clean(&peer.observation(), 1, (WIDTH, HEIGHT))?;
                Ok(gui_bounds)
            });
            let shutdown = runtime.block_on(async {
                timeout(wait, async {
                    peer.shutdown().await;
                    server.shutdown().await;
                })
                .await
            });
            runtime.shutdown_timeout(wait);
            shutdown.context("timed out shutting down mask-self positive control mock")?;
            let gui_bounds = outcome?;
            (context.say)(&format!(
                "privacy mask-self positive control ({backend}): unmasked opendyv gui at {gui_bounds:?} was visibly decoded (rejected by opaque mask check)"
            ));
        }

        // Protected runs with `--mask-self` at native 1280x720 and downscaled `--max-width 640`.
        for (max_width, expected_dims, scale_name) in
            [(WIDTH, (WIDTH, HEIGHT), "native"), (640, (640, 360), "downscaled")]
        {
            let tag = format!("{backend}-{scale_name}");
            let cfg_dir = make_empty_config_dir(supervisor.dir(), &format!("privacy-maskself-{tag}-cfg"))?;
            let guard = ProtectedVideoGuard::new(expected_dims);
            // Retain every decoded frame from frame 1 through drain so we validate frames decoded
            // before `gui_bounds` was queried, every frame while `opendyv gui` was open, and every
            // teardown frame through full drain (zero first-frame or shutdown blind spots).
            struct SelfMaskSample {
                index: usize,
                is_idr: bool,
                first_rtp_at: Instant,
                rgb: Frame,
            }
            let recorded: Arc<Mutex<Vec<SelfMaskSample>>> = Arc::new(Mutex::new(Vec::new()));
            let base_inspector = guard.inspector();
            let recorded_ref = Arc::clone(&recorded);
            let peer = MockPeer::inspecting_frames(Arc::new(move |decoded| {
                base_inspector(decoded)?;
                recorded_ref.lock().unwrap_or_else(|e| e.into_inner()).push(SelfMaskSample {
                    index: decoded.index,
                    is_idr: decoded.is_idr,
                    first_rtp_at: decoded.first_rtp_at,
                    rgb: decoded.rgb.clone(),
                });
                Ok(())
            }));

            let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
            let server = runtime
                .block_on(MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }))?;
            let mw_arg = max_width.to_string();
            let outcome: Result<usize> = runtime.block_on(async {
                let token = synthetic_token()?;
                let name = format!("opendyv-gui-maskself-{tag}");
                let pid = supervisor.start_with(
                    &name,
                    context.app_bin,
                    [
                        "gui",
                        "--mask-self",
                        "--dry-run",
                        "--no-audio",
                        "--no-desktop-overlay",
                        "--no-ice-servers",
                        "--no-discovery",
                        "--max-width",
                        &mw_arg,
                        "--signaling-url",
                        &server.signaling_url(),
                        GUI_SELF_PROMPT,
                    ],
                    &[("OPENDYV_ACCESS_TOKEN", &token), ("OPENDYV_CONFIG_DIR", cfg_dir.to_str().context("cfg")?)],
                    None,
                )?;
                supervisor.wait_for(wait, "GUI mask-self prompt", |_, _| {
                    Ok(peer
                        .observation()
                        .received
                        .iter()
                        .any(|ev| matches!(ev, ClientEvent::InputTextAppend { text, .. } if text == GUI_SELF_PROMPT))
                        .then_some(()))
                })?;
                let gui_bounds =
                    supervisor.wait_for(wait, "window tracker to report opendyv gui bounds", |sup, until| {
                        let probe = probe_windows(sup, until)?;
                        Ok(probe.windows.into_iter().find(|w| w.pid == Some(pid as u32) && w.is_visible).map(|w| w.bounds))
                    })?;

                // Verify opendyv gui REALLY is painted visibly on the live local desktop.
                let desktop_gui_box = scale_rect_to_frame(gui_bounds, (WIDTH, HEIGHT));
                let desktop_label_boxes = labeled_boxes_for_rect(gui_bounds, (WIDTH, HEIGHT), "opendyv");
                let screen_path = supervisor.dir().join(format!("gui-maskself-{tag}.img"));
                supervisor.wait_for(wait, "masked GUI visible on local desktop", |sup, until| {
                    let frame = screen(sup, until, &screen_path)?;
                    Ok(assert_region_masked_opaque(&frame, desktop_gui_box, &desktop_label_boxes).is_err().then_some(()))
                })?;

                // Wait until at least `MIN_PROTECTED_FRAMES_PER_SCALE` recorded frames have
                // `first_rtp_at >= visible_at` (using the exact same timestamp criterion as the
                // final drain assertion, so queued pre-`visible_at` frames cannot short-circuit the
                // wait on slow runners).
                let visible_at = Instant::now();
                supervisor.wait_for(wait, &format!("masked opendyv gui frames ({tag})"), |_, _| {
                    let seen = peer.observation();
                    let Some(video) = seen.video.first() else { return Ok(None) };
                    ensure!(video.error_count == 0, "mask-self video decode error: {:?}", video.errors);
                    let count = recorded
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .filter(|s| s.first_rtp_at >= visible_at)
                        .count();
                    Ok((count >= MIN_PROTECTED_FRAMES_PER_SCALE).then_some(count))
                })?;

                let scaled_gui = scale_rect_to_frame(gui_bounds, expected_dims);
                let label_boxes = labeled_boxes_for_rect(gui_bounds, expected_dims, "opendyv");
                let pattern = Pattern::new(expected_dims.0, expected_dims.1).context("valid pattern")?;
                wait_frame(
                    supervisor,
                    context,
                    &peer,
                    &format!("opendyv gui opaque-masked with exposed fiducial intact ({tag})"),
                    &|frame| {
                        if let Err(err) = assert_region_masked_opaque(frame, scaled_gui, &label_boxes) {
                            return Ok(Err(format!("{tag} gui mask: {err}")));
                        }
                        let comparison = compare_cells_except(frame, &pattern, H264_CELL_TOLERANCE, |cell| {
                            cell_overlaps_decoy(cell, gui_bounds)
                        })?;
                        Ok(verdict(
                            comparison.checked >= 40 && comparison.matches(),
                            format!("{tag}: gui masked opaque, {comparison}"),
                        ))
                    },
                )?;
                let before_close_at = Instant::now();

                let until = deadline(wait)?;
                close_gui(supervisor, pid, until)?;
                let child = supervisor.expect_daemon_exit(pid)?;
                supervisor.finish_expected_daemon(child, until)?;
                expect_closed(supervisor, &peer, pid, until)?;
                supervisor.wait_for(wait, "GUI mask-self workers to exit", |_, _| {
                    Ok(process_group_empty(pid)?.then_some(()))
                })?;
                let seen = peer.observation();
                let total_frames = guard.verify_drained(&seen, MIN_PROTECTED_FRAMES_PER_SCALE)?;

                // Validate EVERY decoded frame from frame 1 through full drain:
                // - During `[visible_at, before_close_at]`, the GUI is open on screen so every
                //   frame must have `scaled_gui` masked opaque AND exposed fiducial cells intact.
                // - Before `visible_at` (before bounds were polled) and after `before_close_at`
                //   (during close/teardown), every frame must be EITHER masked opaque with exposed
                //   fiducial intact OR the pure unoccluded fiducial grid (never unmasked GUI chrome).
                let samples = recorded.lock().unwrap_or_else(|e| e.into_inner());
                ensure!(
                    samples.len() == total_frames,
                    "recorded {} self-mask frames, expected {total_frames} drained frames",
                    samples.len()
                );
                let mut masked_while_open = 0usize;
                for sample in samples.iter() {
                    let masked_ok = assert_region_masked_opaque(&sample.rgb, scaled_gui, &label_boxes).is_ok()
                        && compare_cells_except(&sample.rgb, &pattern, H264_CELL_TOLERANCE, |cell| {
                            cell_overlaps_decoy(cell, gui_bounds)
                        })?
                        .matches();
                    let pure_fiducial_ok = compare_cells_tolerant(&sample.rgb, &pattern, H264_CELL_TOLERANCE)?.matches();
                    let while_open = sample.first_rtp_at >= visible_at && sample.first_rtp_at <= before_close_at;
                    if while_open {
                        ensure!(
                            masked_ok,
                            "frame {} (idr={}) while opendyv gui was open failed opaque self-mask check (pure_fiducial={pure_fiducial_ok})",
                            sample.index,
                            sample.is_idr
                        );
                        masked_while_open += 1;
                    } else {
                        ensure!(
                            masked_ok || pure_fiducial_ok,
                            "frame {} (idr={}) before open or during close leaked unmasked opendyv gui (masked_ok={masked_ok}, pure_fiducial_ok={pure_fiducial_ok})",
                            sample.index,
                            sample.is_idr
                        );
                    }
                }
                ensure!(
                    masked_while_open >= MIN_PROTECTED_FRAMES_PER_SCALE,
                    "expected >= {MIN_PROTECTED_FRAMES_PER_SCALE} masked frames while opendyv gui was open, got {masked_while_open}"
                );
                drop(samples);

                let log_text = fs::read_to_string(supervisor.dir().join("logs").join(format!("{name}.log")))?;
                verify_no_title_or_token_disclosure(&seen, &log_text, &token)?;
                Ok(total_frames)
            });
            let shutdown = runtime.block_on(async {
                timeout(wait, async {
                    peer.shutdown().await;
                    server.shutdown().await;
                })
                .await
            });
            runtime.shutdown_timeout(wait);
            shutdown.context("timed out shutting down mask-self mock")?;
            let total_frames = outcome?;
            (context.say)(&format!(
                "privacy mask-self ({tag}): {total_frames} decoded frames checked through drain, opendyv gui region opaque-masked while surrounding fiducial cells matched"
            ));
        }
        Ok(())
    })();

    let kill_fiducial = supervisor.kill_daemon(fiducial_pid, deadline(wait)?);
    result?;
    kill_fiducial?;
    Ok(())
}

/// 1.5e: AT-SPI2 password-field masking (and `--confirm-on-password-field`) against a minimal
/// accessible `ROLE_PASSWORD_TEXT` widget served over the isolated session D-Bus on both X11
/// (screen coords) and Sway (window-relative coords + `client_origin`), at native and downscaled
/// resolutions, including a fail-closed check when AT-SPI2 is absent and an unmasked positive control.
#[allow(clippy::too_many_arguments)]
fn verify_at_spi_password_masking(
    supervisor: &mut Supervisor,
    context: &Context,
    desktop: &mut Desktop<'_>,
    screen: ScreenCapture,
    sync_extra: &mut dyn FnMut(&mut Supervisor) -> Result<()>,
    after_exit: &mut dyn FnMut(&mut Supervisor, Instant) -> Result<()>,
) -> Result<()> {
    let wait = context.timeout;
    let backend = desktop.backend_arg();

    // On Wayland, `wayland::start` already started a private session `dbus-daemon` at
    // `$XDG_RUNTIME_DIR/bus`. On X11, start one for this test and tear it down afterward.
    let mut x11_dbus_pid: Option<i32> = None;
    if desktop.session == DisplayServer::X11 {
        let runtime = PathBuf::from(supervisor.env("XDG_RUNTIME_DIR").context("no XDG_RUNTIME_DIR")?);
        let bus = runtime.join("bus");
        let address = format!("--address=unix:path={}", bus.display());
        let pid = supervisor.start(
            "dbus-daemon-a11y",
            "dbus-daemon",
            ["--session", "--nofork", "--nopidfile", "--nosyslog", address.as_str()],
        )?;
        x11_dbus_pid = Some(pid);
        supervisor.wait_for(wait, "X11 private session D-Bus socket", |_, _| {
            Ok(fs::metadata(&bus).is_ok_and(|m| m.file_type().is_socket()).then_some(()))
        })?;
    }

    let mask_pw_cfg = make_empty_config_dir(supervisor.dir(), &format!("privacy-a11y-mask-{backend}-cfg"))?;
    write_preferences(
        &mask_pw_cfg,
        &json!({
            "schema": 1,
            "active_profile": "Default",
            "profiles": {
                "Default": {
                    "shields": {
                        "mask_password_fields": true
                    }
                }
            }
        }),
    )?;

    let body_res = (|| -> Result<()> {
        // Fail-closed check: with `mask_password_fields: true` and no AT-SPI2 service on the bus,
        // `opendyv run` must exit nonzero BEFORE sending any signaling offer to MockServer.
        with_mock(wait, MockPeer::new(), None, |_runtime, server, peer, token| {
            let base = server.backend_base_url();
            let before = server.requests().len();
            let out = supervisor.try_run_named_with(
                &format!("opendyv-a11y-missing-{backend}"),
                context.app_bin,
                ["run", "--no-audio", "--no-ice-servers", "--backend-url", &base],
                &[("OPENDYV_ACCESS_TOKEN", token), ("OPENDYV_CONFIG_DIR", mask_pw_cfg.to_str().context("cfg")?)],
                deadline(wait)?,
            )?;
            ensure!(
                libc::WIFEXITED(out.status) && !out.success(),
                "expected nonzero exit with mask_password_fields and no AT-SPI2, got {}",
                describe_status(out.status)
            );
            ensure!(
                out.stderr.contains("The privacy policy cannot be enforced here, so the session did not start")
                    && out.stderr.contains("mask_password_fields"),
                "unexpected stderr for missing AT-SPI2: {}",
                out.stderr
            );
            ensure!(!out.stderr.contains(token) && !out.stdout_text().contains(token), "exposed synthetic token");
            check_requests(server, before, &[(TBO_PRIMARY_PATH, 200)])?;
            ensure!(!peer.observation().channel_opened, "peer opened DataChannel without AT-SPI2");
            Ok(())
        })?;
        (context.say)(&format!(
            "privacy at-spi2 fail-closed ({backend}): mask_password_fields exited nonzero before signaling when AT-SPI2 was absent"
        ));

        if desktop.session == DisplayServer::Wayland {
            desktop.swaymsg(
                supervisor,
                wait,
                &format!(
                    r#"for_window [app_id="^{A11Y_APP_ID}$"] "floating enable, border none, move position {} {}""#,
                    A11Y_WIN_ORIGIN.0, A11Y_WIN_ORIGIN.1
                ),
            )?;
        }

        let (fiducial_pid, mut fiducial_log, fiducial_sock) =
            spawn_fiducial_window(desktop, supervisor, context, "a11y-bg", "opendyv-a11y-bg", "A11y Fiducial Bg")?;

        let pw_log_path = supervisor.dir().join(format!("privacy-a11y-pw-{backend}.jsonl"));
        let pw_sock = supervisor.dir().join(format!("privacy-a11y-pw-{backend}.sock"));
        let mut pw_log = LogTail::new(&pw_log_path);
        let size_arg = format!("{}x{}", A11Y_WIN_SIZE.0, A11Y_WIN_SIZE.1);
        let pos_arg = format!("{},{}", A11Y_WIN_ORIGIN.0, A11Y_WIN_ORIGIN.1);
        let rect_arg =
            format!("{},{},{},{}", A11Y_FIELD_RECT.0, A11Y_FIELD_RECT.1, A11Y_FIELD_RECT.2, A11Y_FIELD_RECT.3);
        let mut pw_args = vec![
            OsStr::new("--backend"),
            OsStr::new(backend),
            OsStr::new("--windowed"),
            OsStr::new("--undecorated"),
            OsStr::new("--app-id"),
            OsStr::new(A11Y_APP_ID),
            OsStr::new("--title"),
            OsStr::new(A11Y_TITLE),
            OsStr::new("--size"),
            OsStr::new(&size_arg),
            OsStr::new("--a11y-password-rect"),
            OsStr::new(&rect_arg),
            OsStr::new("--log"),
            pw_log_path.as_os_str(),
            OsStr::new("--barrier-sock"),
            pw_sock.as_os_str(),
        ];
        if desktop.session == DisplayServer::X11 {
            pw_args.extend([OsStr::new("--always-on-top"), OsStr::new("--position"), OsStr::new(&pos_arg)]);
        } else {
            pw_args.extend([OsStr::new("--redraw-ms"), OsStr::new("50")]);
        }

        let pw_pid = match supervisor.start(&format!("opendyv-lab-a11y-pw-{backend}"), context.lab_bin, pw_args) {
            Ok(pid) => pid,
            Err(err) => {
                let _ = supervisor.kill_daemon(fiducial_pid, deadline(wait)?);
                return Err(err);
            }
        };

        let inner_res = (|| -> Result<()> {
            pw_log.wait(supervisor, wait, "AT-SPI2 password widget presented", |ev| {
                matches!(ev, Event::Presented { .. })
            })?;
            let win_bounds = place_and_focus_window(
                desktop,
                supervisor,
                wait,
                pw_pid as u32,
                Some(fiducial_pid as u32),
                A11Y_APP_ID,
                A11Y_TITLE,
                A11Y_WIN_ORIGIN,
                A11Y_WIN_SIZE,
                0,
            )?;
            stack_window_above_fiducial_on_x11(desktop, supervisor, wait, pw_pid as u32, fiducial_pid as u32)?;

            // Screen coordinates of the bright-magenta password box inside the undecorated/borderless window.
            let field_screen: Rect = (
                win_bounds.0 + A11Y_FIELD_RECT.0,
                win_bounds.1 + A11Y_FIELD_RECT.1,
                A11Y_FIELD_RECT.2,
                A11Y_FIELD_RECT.3,
            );
            let padded_field: Rect = (
                field_screen.0 - A11Y_PAD_PX,
                field_screen.1 - A11Y_PAD_PX,
                field_screen.2 + (A11Y_PAD_PX as u32) * 2,
                field_screen.3 + (A11Y_PAD_PX as u32) * 2,
            );
            let field_center = (
                f64::from(field_screen.0) + f64::from(field_screen.2) / 2.0,
                f64::from(field_screen.1) + f64::from(field_screen.3) / 2.0,
            );

            // Confirm bright magenta REALLY appears inside the password box on the live desktop.
            let screen_path = supervisor.dir().join(format!("a11y-password-screen-{backend}.img"));
            supervisor.wait_for(wait, "reference capture to show magenta password box", |sup, until| {
                let frame = screen(sup, until, &screen_path)?;
                let center = frame.pixel(field_center.0 as u32, field_center.1 as u32);
                let (count, _) = scan_magenta_rgb(&frame);
                Ok((center == MAGENTA && count >= MIN_A11Y_MAGENTA_RGB).then_some(()))
            })?;

            // Positive control: without `mask_password_fields`, bright magenta decodes and click lands.
            {
                let empty_cfg = make_empty_config_dir(supervisor.dir(), &format!("privacy-a11y-pos-{backend}-cfg"))?;
                let detected_rgb = Arc::new(AtomicUsize::new(0));
                let detected_yuv = Arc::new(AtomicUsize::new(0));
                let rejected = Arc::new(AtomicBool::new(false));
                let (rgb_ref, yuv_ref, rej_ref) =
                    (Arc::clone(&detected_rgb), Arc::clone(&detected_yuv), Arc::clone(&rejected));
                let peer = MockPeer::inspecting_frames(Arc::new(move |decoded| {
                    let report = scan_magenta(decoded);
                    rgb_ref.fetch_max(report.rgb_pixels, Ordering::AcqRel);
                    yuv_ref.fetch_max(report.yuv_samples, Ordering::AcqRel);
                    if assert_no_magenta(decoded).is_err() {
                        rej_ref.store(true, Ordering::Release);
                    }
                    Ok(())
                }));
                with_mock(wait, peer, None, |runtime, server, peer, token| {
                    let base = server.backend_base_url();
                    let name = format!("opendyv-a11y-pos-{backend}");
                    let pid = supervisor.start_with(
                        &name,
                        context.app_bin,
                        ["run", "--no-audio", "--no-ice-servers", "--backend-url", &base],
                        &[("OPENDYV_ACCESS_TOKEN", token), ("OPENDYV_CONFIG_DIR", empty_cfg.to_str().context("cfg")?)],
                        None,
                    )?;
                    supervisor.wait_for(wait, "a11y positive-control DataChannel", |_, _| {
                        Ok(peer.observation().channel_opened.then_some(()))
                    })?;
                    supervisor.wait_for(wait, "unmasked password box to decode magenta", |_, _| {
                        let seen = peer.observation();
                        let Some(video) = seen.video.first() else { return Ok(None) };
                        ensure!(video.error_count == 0, "a11y positive-control video error: {:?}", video.errors);
                        Ok((detected_rgb.load(Ordering::Acquire) >= MIN_A11Y_MAGENTA_RGB
                            && detected_yuv.load(Ordering::Acquire) >= MIN_A11Y_MAGENTA_YUV
                            && rejected.load(Ordering::Acquire))
                        .then_some(()))
                    })?;
                    let mut wire = WireSession::new(runtime, peer, wait);
                    desktop.drain_log(supervisor, &mut pw_log, &pw_sock, wait, "a11y pos pre-drain", sync_extra)?;
                    wire.send_one(supervisor, "a11y-pos-click", click_at(field_center), ExpectedResult::Succeeded)?;
                    pw_log.wait(supervisor, wait, "positive-control click in password box", |ev| {
                        matches!(ev, Event::Button { button: Button::Left, pressed: true, .. })
                    })?;
                    let until = deadline(wait)?;
                    let child = supervisor.expect_daemon_exit(pid)?;
                    wire.send_stop("stop-a11y-pos")?;
                    supervisor.finish_expected_daemon(child, until)?;
                    expect_closed(supervisor, peer, pid, until)?;
                    assert_video_drained_clean(&peer.observation(), 1, (WIDTH, HEIGHT))?;
                    after_exit(supervisor, until)?;
                    Ok(())
                })?;
                (context.say)(&format!(
                    "privacy at-spi2 positive control ({backend}): unmasked password widget decoded {} magenta RGB / {} YUV samples and received click",
                    detected_rgb.load(Ordering::Acquire),
                    detected_yuv.load(Ordering::Acquire)
                ));
            }

            // Protected runs with `mask_password_fields: true` at native 1280x720 and downscaled 640x360.
            for (max_width, expected_dims, scale_name) in
                [(WIDTH, (WIDTH, HEIGHT), "native"), (640, (640, 360), "downscaled")]
            {
                let tag = format!("{backend}-{scale_name}");
                let guard = ProtectedVideoGuard::new(expected_dims);
                let peer = MockPeer::inspecting_frames(guard.inspector());

                let total_frames = with_mock(wait, peer, None, |runtime, server, peer, token| {
                    let base = server.backend_base_url();
                    let mw_arg = max_width.to_string();
                    let name = format!("opendyv-a11y-mask-{tag}");
                    let pid = supervisor.start_with(
                        &name,
                        context.app_bin,
                        ["run", "--no-audio", "--no-ice-servers", "--backend-url", &base, "--max-width", &mw_arg],
                        &[
                            ("OPENDYV_ACCESS_TOKEN", token),
                            ("OPENDYV_CONFIG_DIR", mask_pw_cfg.to_str().context("cfg")?),
                        ],
                        None,
                    )?;
                    supervisor.wait_for(wait, "a11y protected DataChannel", |_, _| {
                        Ok(peer.observation().channel_opened.then_some(()))
                    })?;
                    check_requests(server, 0, &[(TBO_PRIMARY_PATH, 200), (SIGNALING_PATH, 200)])?;

                    wait_for_new_frames(
                        supervisor,
                        wait,
                        peer,
                        0,
                        MIN_PROTECTED_FRAMES_PER_SCALE,
                        &format!("masked AT-SPI2 password frames ({tag})"),
                    )?;

                    // Verify the padded password box is masked opaque with `[REDACTED: Password]`
                    // while exposed fiducial cells outside the password window remain intact.
                    let scaled_pw = scale_rect_to_frame(padded_field, expected_dims);
                    let label_boxes = labeled_boxes_for_rect(padded_field, expected_dims, "Password");
                    let pattern = Pattern::new(expected_dims.0, expected_dims.1).context("valid pattern")?;
                    wait_frame(
                        supervisor,
                        context,
                        peer,
                        &format!("AT-SPI2 password field opaque-masked ({tag})"),
                        &|frame| {
                            if let Err(err) = assert_region_masked_opaque(frame, scaled_pw, &label_boxes) {
                                return Ok(Err(format!("{tag} password mask: {err}")));
                            }
                            let comparison = compare_cells_except(frame, &pattern, H264_CELL_TOLERANCE, |cell| {
                                cell_overlaps_decoy(cell, win_bounds)
                            })?;
                            Ok(verdict(
                                comparison.checked >= 60 && comparison.matches(),
                                format!("{tag}: password field masked opaque, {comparison}"),
                            ))
                        },
                    )?;

                    let mut wire = WireSession::new(runtime, peer, wait);
                    desktop.drain_log(supervisor, &mut pw_log, &pw_sock, wait, "a11y pre-block drain", sync_extra)?;
                    let (fx_w, fy_w) = desktop_to_wire(field_center, expected_dims);
                    wire.send_one(
                        supervisor,
                        &format!("a11y-{tag}-click-pw"),
                        click_at((fx_w, fy_w)),
                        ExpectedResult::Blocked(&["masked_region"]),
                    )?;
                    desktop.assert_no_events(
                        supervisor,
                        &mut pw_log,
                        &pw_sock,
                        wait,
                        &format!("password box blocked ({tag})"),
                        sync_extra,
                    )?;

                    // Exposed fiducial click outside the password window must still succeed.
                    desktop.drain_log(
                        supervisor,
                        &mut fiducial_log,
                        &fiducial_sock,
                        wait,
                        "a11y fiducial pre-drain",
                        sync_extra,
                    )?;
                    verify_exposed_click(
                        supervisor,
                        &mut wire,
                        &mut fiducial_log,
                        wait,
                        &format!("a11y-{tag}-exposed"),
                        EXPOSED_CELL_A,
                        expected_dims,
                    )?;

                    let until = deadline(wait)?;
                    let child = supervisor.expect_daemon_exit(pid)?;
                    wire.send_stop(&format!("stop-a11y-{tag}"))?;
                    supervisor.finish_expected_daemon(child, until)?;
                    expect_closed(supervisor, peer, pid, until)?;
                    let seen = peer.observation();
                    let frames = guard.verify_drained(&seen, MIN_PROTECTED_FRAMES_PER_SCALE)?;
                    let log_text = fs::read_to_string(supervisor.dir().join("logs").join(format!("{name}.log")))?;
                    verify_no_secret_in_output(&seen, &log_text, &[A11Y_TITLE], token)?;
                    after_exit(supervisor, until)?;
                    Ok(frames)
                })?;

                (context.say)(&format!(
                    "privacy at-spi2 password mask ({tag}): {total_frames} decoded frames checked through drain (0 magenta RGB/YUV), password box opaque-masked and clicks blocked (0 events), exposed fiducial click succeeded"
                ));
            }

            // Verify `--confirm-on-password-field` rejects keyboard typing locally when the
            // AT-SPI2 password widget is focused (non-interactive stdin, no server `confirm`).
            {
                let empty_cfg =
                    make_empty_config_dir(supervisor.dir(), &format!("privacy-a11y-confirm-{backend}-cfg"))?;
                let _ = place_and_focus_window(
                    desktop,
                    supervisor,
                    wait,
                    pw_pid as u32,
                    Some(fiducial_pid as u32),
                    A11Y_APP_ID,
                    A11Y_TITLE,
                    A11Y_WIN_ORIGIN,
                    A11Y_WIN_SIZE,
                    0,
                )?;
                with_mock(wait, MockPeer::new(), None, |runtime, server, peer, token| {
                    let base = server.backend_base_url();
                    let name = format!("opendyv-a11y-confirm-{backend}");
                    let pid = supervisor.start_with(
                        &name,
                        context.app_bin,
                        [
                            "run",
                            "--no-audio",
                            "--no-ice-servers",
                            "--backend-url",
                            &base,
                            "--confirm-on-password-field",
                        ],
                        &[("OPENDYV_ACCESS_TOKEN", token), ("OPENDYV_CONFIG_DIR", empty_cfg.to_str().context("cfg")?)],
                        None,
                    )?;
                    supervisor.wait_for(wait, "confirm-on-password-field DataChannel", |_, _| {
                        Ok(peer.observation().channel_opened.then_some(()))
                    })?;

                    let mut wire = WireSession::new(runtime, peer, wait);
                    desktop.drain_log(supervisor, &mut pw_log, &pw_sock, wait, "pw confirm pre-drain", sync_extra)?;
                    wire.send_one(
                        supervisor,
                        "a11y-confirm-type",
                        parse_dsl_line("type synthetic-pass")?,
                        ExpectedResult::Blocked(&["confirmation_unavailable"]),
                    )?;
                    desktop.assert_no_events(
                        supervisor,
                        &mut pw_log,
                        &pw_sock,
                        wait,
                        "password field confirm blocked",
                        sync_extra,
                    )?;

                    let until = deadline(wait)?;
                    let child = supervisor.expect_daemon_exit(pid)?;
                    wire.send_stop("stop-a11y-confirm")?;
                    supervisor.finish_expected_daemon(child, until)?;
                    expect_closed(supervisor, peer, pid, until)?;
                    let log_text = fs::read_to_string(supervisor.dir().join("logs").join(format!("{name}.log")))?;
                    verify_no_secret_in_output(&peer.observation(), &log_text, &[A11Y_TITLE], token)?;
                    after_exit(supervisor, until)?;
                    Ok(())
                })?;
                (context.say)(&format!(
                    "privacy confirm-on-password-field ({backend}): focused AT-SPI2 password widget rejected typing locally with confirmation_unavailable (0 key events)"
                ));
            }
            Ok(())
        })();

        let kill_pw = supervisor.kill_daemon(pw_pid, deadline(wait)?);
        let kill_bg = supervisor.kill_daemon(fiducial_pid, deadline(wait)?);
        inner_res?;
        kill_pw?;
        kill_bg?;
        Ok(())
    })();

    if let Some(pid) = x11_dbus_pid {
        let kill_dbus = supervisor.kill_daemon(pid, deadline(wait)?);
        body_res?;
        kill_dbus?;
    } else {
        body_res?;
    }
    Ok(())
}

/// Runs proposed behavior 1.5 of #192 end to end on the active isolated X11 or headless Sway
/// desktop:
/// - 1.5a: Wayland tracking unavailable + `--deny-app` fails closed before signaling
/// - 1.5b: `--mask-unknown-windows` masks a fresh mid-session magenta popup from its first visible
///   frame and blocks input to it (native and downscaled, plus positive control)
/// - 1.5c: `--deny-hotkeys` (including `hold` + `press` and `hold` + `text` synthesis),
///   `--confirm-on-app-switch`, and `--confirm-on-terminal-type` (non-interactive rejection and
///   interactive PTY prompt/deny/approve without any server `confirm`)
/// - 1.5d: `--mask-self` hides `opendyv gui` on decoded frames (native and downscaled, plus
///   positive control)
/// - 1.5e: AT-SPI2 password-field masking and `--confirm-on-password-field` (fail-closed without
///   AT-SPI2, positive control, native and downscaled masking + click blocking)
#[allow(clippy::too_many_arguments)]
pub fn verify_privacy_controls_suite(
    supervisor: &mut Supervisor,
    context: &Context,
    session: DisplayServer,
    wayland_input: Option<&mut InputWorker>,
    screen: ScreenCapture,
    close_gui: CloseGui,
    mut sync_extra: impl FnMut(&mut Supervisor) -> Result<()>,
    mut after_exit: impl FnMut(&mut Supervisor, Instant) -> Result<()>,
) -> Result<()> {
    let wait = context.timeout;
    let mut desktop = Desktop { session, wayland_input };
    desktop.prepare(supervisor, wait)?;

    if session == DisplayServer::Wayland {
        verify_wayland_tracking_unavailable(supervisor, context)?;
    }

    verify_mask_unknown_windows(supervisor, context, &mut desktop, screen, &mut sync_extra, &mut after_exit)?;
    verify_deny_hotkeys(supervisor, context, &mut desktop, &mut sync_extra, &mut after_exit)?;
    verify_confirm_on_app_switch(supervisor, context, &mut desktop, &mut sync_extra, &mut after_exit)?;
    verify_confirm_on_terminal_type(supervisor, context, &mut desktop, &mut sync_extra, &mut after_exit)?;
    verify_mask_self_gui(supervisor, context, &mut desktop, screen, close_gui)?;
    verify_at_spi_password_masking(supervisor, context, &mut desktop, screen, &mut sync_extra, &mut after_exit)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_privacy_prompt_extracts_code_text_and_advances_cursor() {
        let stream = "Connected to Skydive session s1\r\n\
            [privacy #a1b2c3] \"Allow the next action to switch to another app (App Beta)?\" -> reply [y a1b2c3 / n]: n\r\n\
            [privacy #d4e5f6] \"Allow the next action to type into a terminal (Alacritty)?\" -> reply [y d4e5f6 / n]: ";
        let (code1, text1, next1) = parse_privacy_prompt(stream, 0).unwrap();
        assert_eq!(code1, "a1b2c3");
        assert!(text1.contains("Allow the next action to switch to another app"));
        let (code2, text2, next2) = parse_privacy_prompt(stream, next1).unwrap();
        assert_eq!(code2, "d4e5f6");
        assert!(text2.contains("Allow the next action to type into a terminal"));
        assert!(parse_privacy_prompt(stream, next2).is_none());
    }

    #[test]
    fn parse_privacy_prompt_waits_for_complete_reply_footer() {
        let partial = "[privacy #a1b2c3] \"Allow the next action to type into a terminal?\" -> reply [y ";
        assert!(parse_privacy_prompt(partial, 0).is_none());
    }
}
