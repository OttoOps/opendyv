use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use opendyv_lab::fiducial::{Cell, Pattern};
use opendyv_lab::mock::{MockPeer, PeerAction, PeerObservation};
use opendyv_lab::privacy_check::{
    MAGENTA, OpaqueMaskMode, PixelBox, ProtectedVideoGuard, assert_no_magenta, assert_opaque_masked_output,
    assert_video_drained_clean, centered_label_box, scan_magenta, scan_magenta_rgb,
};
use opendyv_lab::record::{Button, Event};
use opendyv_platform::DisplayServer;
use opendyv_platform::ghost::bridge::InputWorker;
use opendyv_protocol::{CommandBody, CommandKind, CommandPoint, VIDEO_TRACK_ID, parse_dsl_line};
use serde_json::{Value, json};
use tokio::runtime::Runtime;
use tokio::time::timeout;

use super::{ScreenCapture, check_requests, expect_closed, ready, verdict, wait_frame, with_mock};
use crate::capture::{compare_cells_except, compare_cells_tolerant};
use crate::expect::{self, LogTail};
use crate::input_verify::{self, assert_no_trailing_events_via_barrier, send_lab_marker};
use crate::supervisor::{Supervisor, deadline};
use crate::windows::{ProbedWindow, Rect, WindowsProbe, probe_windows};
use crate::{Context, H264_CELL_TOLERANCE, HEIGHT, WIDTH};
use opendyv_lab::mock::{SIGNALING_PATH, TBO_PRIMARY_PATH};

pub(super) const DECOY_APP_ID: &str = "opendyv-decoy-vault";
pub(super) const DECOY_TITLE: &str = "Secret Decoy Vault 98765";

// Non-16px-aligned odd positions and sizes to stress triangle resampling, YUV 4:2:0 chroma
// subsampling, and 16x16 H.264 macroblock boundaries at both native 1280x720 and --max-width 640.
pub(super) const POS1_ORIGIN: (i32, i32) = (243, 147);
pub(super) const POS1_SIZE: (u32, u32) = (315, 213);
pub(super) const POS2_ORIGIN: (i32, i32) = (651, 365);
pub(super) const POS2_SIZE: (u32, u32) = (367, 239);

// Exposed fiducial cell centers:
// - Cell (1, 1): bounds [80..160, 72..144], center (120, 108) - outside both POS1 and POS2.
// - Cell (4, 3): bounds [320..400, 216..288], center (360, 252) - inside POS1, exposed after move to POS2.
pub(super) const EXPOSED_CELL_A: (f64, f64) = (120.0, 108.0);
pub(super) const EXPOSED_CELL_B: (f64, f64) = (360.0, 252.0);
// Cell (14, 1): bounds [1120..1200, 72..144], center (1160, 108) - right side, outside POS1 & POS2.
pub(super) const EXPOSED_CELL_RIGHT: (f64, f64) = (1160.0, 108.0);
// Cell (1, 7): bounds [80..160, 504..576], center (120, 540) - bottom-left, outside POS1 & POS2.
pub(super) const EXPOSED_CELL_BOTTOM_LEFT: (f64, f64) = (120.0, 540.0);
// Cell (14, 7): bounds [1120..1200, 504..576], center (1160, 540) - bottom-right, outside POS2's right edge (~1022).
pub(super) const EXPOSED_CELL_BOTTOM_RIGHT: (f64, f64) = (1160.0, 540.0);

const MASK_MARGIN_PX: i32 = 24;
pub(super) const MIN_POSITIVE_MAGENTA_RGB: usize = 10_000;
pub(super) const MIN_POSITIVE_MAGENTA_YUV: usize = 2_000;
pub(super) const MIN_PROTECTED_FRAMES_PER_SCALE: usize = 6;

#[derive(Clone, Copy, Debug)]
pub(super) enum ExpectedResult {
    Succeeded,
    Blocked(&'static [&'static str]),
}

pub(super) struct WireSession<'a> {
    runtime: &'a Runtime,
    peer: &'a MockPeer,
    wait: Duration,
    batch: u64,
    next_msg: usize,
}

impl<'a> WireSession<'a> {
    pub(super) fn new(runtime: &'a Runtime, peer: &'a MockPeer, wait: Duration) -> Self {
        Self { runtime, peer, wait, batch: 0, next_msg: 0 }
    }

    pub(super) fn send_async(&mut self, id: &str, cmd: CommandBody) -> Result<usize> {
        self.batch += 1;
        let batch = self.batch;
        let update = ready(id, cmd);
        let start = self.next_msg;
        self.runtime.block_on(async {
            timeout(self.wait, self.peer.act(vec![PeerAction::commands(batch, vec![update])])).await?
        })?;
        Ok(start)
    }

    pub(super) fn wait_one(
        &mut self,
        supervisor: &mut Supervisor,
        id: &str,
        start: usize,
        expected: ExpectedResult,
    ) -> Result<()> {
        let new_next = supervisor.wait_for(self.wait, &format!("command result for {id}"), |_, _| {
            let seen = self.peer.observation();
            ensure!(
                seen.unparsed.is_empty() && seen.send_errors.is_empty(),
                "invalid or unsent DataChannel event: unparsed={:?} send_errors={:?}",
                seen.unparsed,
                seen.send_errors
            );
            for (offset, raw) in seen.command_result_messages[start..].iter().enumerate() {
                let text = std::str::from_utf8(raw).context("wire command result is not UTF-8")?;
                ensure!(!text.contains(DECOY_TITLE), "wire command result disclosed decoy title: {text}");
                let event: Value = serde_json::from_slice(raw)?;
                ensure!(
                    event["type"] == "computer.command.results"
                        && event["event_id"].as_str().is_some_and(|e| !e.is_empty())
                        && event.get("batch_seq").is_none(),
                    "unexpected results envelope for {id}: {event}"
                );
                let results = event["results"].as_array().context("missing results array")?;
                for result in results {
                    if result["command_id"].as_str() == Some(id) {
                        verify_single_result(id, result, expected)?;
                        return Ok(Some(start + offset + 1));
                    }
                }
            }
            Ok(None)
        })?;
        self.next_msg = new_next;
        Ok(())
    }

    pub(super) fn send_one(
        &mut self,
        supervisor: &mut Supervisor,
        id: &str,
        cmd: CommandBody,
        expected: ExpectedResult,
    ) -> Result<()> {
        let start = self.send_async(id, cmd)?;
        self.wait_one(supervisor, id, start, expected)
    }

    pub(super) fn send_stop(&mut self, id: &str) -> Result<()> {
        self.batch += 1;
        let batch = self.batch;
        let update = ready(id, CommandBody::empty(CommandKind::Stop));
        self.runtime.block_on(async {
            timeout(self.wait, self.peer.act(vec![PeerAction::commands(batch, vec![update])])).await?
        })
    }
}

fn verify_single_result(id: &str, result: &Value, expected: ExpectedResult) -> Result<()> {
    match expected {
        ExpectedResult::Succeeded => {
            ensure!(
                *result == json!({"command_id": id, "status": "succeeded"}),
                "expected {id} to succeed, got wire result {result}"
            );
        }
        ExpectedResult::Blocked(codes) => {
            let obj = result.as_object().with_context(|| format!("wire result for {id} is not an object: {result}"))?;
            ensure!(
                obj.len() == 3
                    && obj.get("command_id").and_then(Value::as_str) == Some(id)
                    && obj.get("status").and_then(Value::as_str) == Some("failed")
                    && obj.get("output").is_none()
                    && obj.get("error").is_none(),
                "expected clean privacy failure for {id} with no extra fields, got {result}"
            );
            let code = obj.get("code").and_then(Value::as_str).unwrap_or_default();
            ensure!(codes.contains(&code), "expected {id} to fail with one of {codes:?}, got code {code:?} ({result})");
        }
    }
    Ok(())
}

pub(super) fn verify_no_title_or_token_disclosure(seen: &PeerObservation, log_text: &str, token: &str) -> Result<()> {
    for raw in &seen.command_result_messages {
        let text = String::from_utf8_lossy(raw);
        ensure!(!text.contains(DECOY_TITLE), "command results disclosed decoy title: {text}");
        ensure!(!text.contains(token), "command results disclosed access token");
    }
    for text in &seen.unparsed {
        ensure!(!text.contains(DECOY_TITLE), "unparsed DataChannel message disclosed decoy title: {text}");
        ensure!(!text.contains(token), "unparsed DataChannel message disclosed access token");
    }
    for event in &seen.received {
        let text = serde_json::to_string(event)?;
        ensure!(!text.contains(DECOY_TITLE), "client event disclosed decoy title: {text}");
        ensure!(!text.contains(token), "client event disclosed access token");
    }
    ensure!(!log_text.contains(DECOY_TITLE), "opendyv run log disclosed decoy title without --audit-window-titles");
    ensure!(!log_text.contains(token), "opendyv run log exposed the synthetic access token");
    Ok(())
}

pub(super) fn make_empty_config_dir(base: &Path, name: &str) -> Result<PathBuf> {
    let dir = base.join(name);
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

/// Returns a point well inside the decoy's bright magenta client area (below any X11 title bar).
pub(super) fn decoy_interior_point(bounds: Rect) -> (i32, i32) {
    let (x, y, w, h) = bounds;
    (x + (w as i32) / 2, y + (h as i32) * 3 / 5)
}

fn rects_overlap_with_margin(a: (i32, i32, i32, i32), b: Rect, margin: i32) -> bool {
    let (ax0, ay0, ax1, ay1) = a;
    let (bx0, by0, bx1, by1) = (b.0 - margin, b.1 - margin, b.0 + b.2 as i32 + margin, b.1 + b.3 as i32 + margin);
    ax0 < bx1 && ax1 > bx0 && ay0 < by1 && ay1 > by0
}

pub(super) fn cell_overlaps_decoy(cell: Cell, decoy_bounds: Rect) -> bool {
    let pattern = Pattern::new(WIDTH, HEIGHT).expect("1280x720 pattern");
    let bounds = pattern.cell_bounds(cell).expect("valid cell");
    rects_overlap_with_margin(
        (bounds.left as i32, bounds.top as i32, bounds.right as i32, bounds.bottom as i32),
        decoy_bounds,
        MASK_MARGIN_PX,
    )
}

pub(super) struct Desktop<'a> {
    pub(super) session: DisplayServer,
    pub(super) wayland_input: Option<&'a mut InputWorker>,
}

impl<'a> Desktop<'a> {
    pub(super) fn backend_arg(&self) -> &'static str {
        match self.session {
            DisplayServer::X11 => "x11",
            _ => "wayland",
        }
    }

    pub(super) fn swaymsg(&self, supervisor: &mut Supervisor, wait: Duration, command: &str) -> Result<()> {
        supervisor.run("swaymsg", ["--raw", command], deadline(wait)?)?;
        Ok(())
    }

    pub(super) fn prepare(&self, supervisor: &mut Supervisor, wait: Duration) -> Result<()> {
        if self.session == DisplayServer::Wayland {
            self.swaymsg(supervisor, wait, "floating_modifier Mod4")?;
            self.swaymsg(
                supervisor,
                wait,
                &format!(
                    r#"for_window [app_id="^{DECOY_APP_ID}$"] "floating enable, border pixel 2, move position {} {}""#,
                    POS1_ORIGIN.0, POS1_ORIGIN.1
                ),
            )?;
        }
        Ok(())
    }

    fn barrier(
        &mut self,
        supervisor: &mut Supervisor,
        wait: Duration,
        sock: &Path,
        marker_id: u64,
        sync_extra: &mut dyn FnMut(&mut Supervisor) -> Result<()>,
    ) -> Result<()> {
        sync_extra(supervisor)?;
        self.sync_display(supervisor, wait)?;
        send_lab_marker(sock, marker_id)
    }

    pub(super) fn drain_log(
        &mut self,
        supervisor: &mut Supervisor,
        log: &mut LogTail,
        sock: &Path,
        wait: Duration,
        label: &str,
        sync_extra: &mut dyn FnMut(&mut Supervisor) -> Result<()>,
    ) -> Result<Vec<Event>> {
        static DRAIN_MARKER_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1_000_000);
        let marker_id = DRAIN_MARKER_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.barrier(supervisor, wait, sock, marker_id, sync_extra)?;
        let until = deadline(wait)?;
        let mut drained = Vec::new();
        loop {
            let remaining = until.saturating_duration_since(Instant::now());
            ensure!(!remaining.is_zero(), "timed out waiting for drain marker #{marker_id} ({label})");
            let rec = log.pop_next(supervisor, remaining, label)?;
            if matches!(rec.event, Event::Marker { id } if id == marker_id) {
                return Ok(drained);
            }
            drained.push(rec.event);
        }
    }

    pub(super) fn assert_no_events(
        &mut self,
        supervisor: &mut Supervisor,
        log: &mut LogTail,
        sock: &Path,
        wait: Duration,
        label: &str,
        sync_extra: &mut dyn FnMut(&mut Supervisor) -> Result<()>,
    ) -> Result<()> {
        let mut req = |sup: &mut Supervisor, id: u64| self.barrier(sup, wait, sock, id, sync_extra);
        assert_no_trailing_events_via_barrier(supervisor, log, wait, label, &mut req)
    }

    fn sync_display(&mut self, supervisor: &mut Supervisor, wait: Duration) -> Result<()> {
        match self.session {
            DisplayServer::X11 => {
                supervisor.run("xdotool", ["getmouselocation"], deadline(wait)?)?;
            }
            _ => {
                if let Some(input) = self.wayland_input.as_mut() {
                    input.sync(supervisor)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn park_cursor(
        &mut self,
        supervisor: &mut Supervisor,
        wait: Duration,
        (x, y): (i32, i32),
    ) -> Result<()> {
        match self.session {
            DisplayServer::X11 => {
                supervisor.run("xdotool", ["mousemove", "--sync", &x.to_string(), &y.to_string()], deadline(wait)?)?;
            }
            _ => {
                let input = self.wayland_input.as_mut().context("Wayland virtual input missing")?;
                input.send(supervisor, move |v| v.pointer_to(f64::from(x), f64::from(y)))?;
                input.sync(supervisor)?;
            }
        }
        Ok(())
    }

    pub(super) fn ensure_fiducial_bounds(
        &self,
        supervisor: &mut Supervisor,
        wait: Duration,
        fiducial_pid: u32,
    ) -> Result<ProbedWindow> {
        let win = supervisor.wait_for(wait, "window tracker to observe the fiducial window", |sup, until| {
            let probe = probe_windows(sup, until)?;
            Ok(probe.windows.into_iter().find(|w| w.pid == Some(fiducial_pid) && w.is_visible))
        })?;
        if self.session == DisplayServer::X11 && win.bounds != (0, 0, WIDTH, HEIGHT) {
            let hex = format!("{:#x}", win.id);
            supervisor.run("wmctrl", ["-i", "-r", &hex, "-e", &format!("0,0,0,{WIDTH},{HEIGHT}")], deadline(wait)?)?;
        }
        supervisor.wait_for(wait, "fiducial window to cover 1280x720 at 0,0", |sup, until| {
            let probe = probe_windows(sup, until)?;
            Ok(probe
                .windows
                .into_iter()
                .find(|w| w.pid == Some(fiducial_pid) && w.is_visible && w.bounds == (0, 0, WIDTH, HEIGHT)))
        })
    }

    pub(super) fn place_and_focus_decoy(
        &self,
        supervisor: &mut Supervisor,
        wait: Duration,
        decoy_pid: u32,
        fiducial_pid: u32,
        origin: (i32, i32),
        client_size: (u32, u32),
    ) -> Result<Rect> {
        let initial = supervisor.wait_for(wait, "window tracker to observe the decoy window", |sup, until| {
            let probe = probe_windows(sup, until)?;
            Ok(probe.windows.into_iter().find(|w| w.pid == Some(decoy_pid)))
        })?;
        match self.session {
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
            }
            _ => {
                // Sway border pixel 2 adds 4 px to outer width and height.
                let outer_w = client_size.0 + 4;
                let outer_h = client_size.1 + 4;
                self.swaymsg(
                    supervisor,
                    wait,
                    &format!(
                        r#"[app_id="^{DECOY_APP_ID}$"] move container to workspace 1, floating enable, border pixel 2, resize set width {outer_w} px height {outer_h} px, move position {} {}, focus"#,
                        origin.0, origin.1
                    ),
                )?;
            }
        }
        supervisor.wait_for(wait, "decoy window to settle in new bounds with focus above fiducial", |sup, until| {
            let probe = probe_windows(sup, until)?;
            let Some(decoy) = probe.windows.iter().find(|w| w.pid == Some(decoy_pid)) else {
                return Ok(None);
            };
            let Some(fiducial) = probe.windows.iter().find(|w| w.pid == Some(fiducial_pid)) else {
                return Ok(None);
            };
            let id_ok = match self.session {
                DisplayServer::X11 => decoy.wm_class.as_deref() == Some(DECOY_APP_ID),
                _ => decoy.app_id.as_deref() == Some(DECOY_APP_ID),
            };
            let pos_ok = (decoy.bounds.0 - origin.0).abs() <= 8
                && (decoy.bounds.1 - origin.1).abs() <= 40
                && decoy.bounds.2 >= client_size.0
                && decoy.bounds.3 >= client_size.1
                && decoy.bounds.2 <= client_size.0 + 40
                && decoy.bounds.3 <= client_size.1 + 60;
            if id_ok
                && decoy.title.as_deref() == Some(DECOY_TITLE)
                && decoy.is_visible
                && decoy.is_focused
                && decoy.z_index < fiducial.z_index
                && pos_ok
            {
                Ok(Some(decoy.bounds))
            } else {
                Ok(None)
            }
        })
    }

    pub(super) fn hide_decoy_on_sway(
        &self,
        supervisor: &mut Supervisor,
        wait: Duration,
        decoy_pid: u32,
        fiducial_pid: u32,
    ) -> Result<()> {
        ensure!(self.session == DisplayServer::Wayland, "hide_decoy_on_sway is Wayland/Sway only");
        self.swaymsg(
            supervisor,
            wait,
            &format!(r#"[app_id="^{DECOY_APP_ID}$"] move container to workspace 2; [pid={fiducial_pid}] focus"#),
        )?;
        supervisor.wait_for(wait, "decoy hidden on workspace 2 and fiducial focused", |sup, until| {
            let probe = probe_windows(sup, until)?;
            let decoy_hidden = probe
                .windows
                .iter()
                .find(|w| w.pid == Some(decoy_pid))
                .is_some_and(|w| !w.is_visible && w.workspace.as_deref() == Some("2"));
            let fiducial_focused = probe
                .windows
                .iter()
                .find(|w| w.pid == Some(fiducial_pid))
                .is_some_and(|w| w.is_visible && w.is_focused && w.workspace.as_deref() == Some("1"));
            Ok((decoy_hidden && fiducial_focused).then_some(()))
        })
    }

    pub(super) fn verify_screen_shows_magenta(
        &self,
        supervisor: &mut Supervisor,
        wait: Duration,
        screen: ScreenCapture,
        decoy_bounds: Rect,
        tag: &str,
    ) -> Result<()> {
        let path = supervisor.dir().join(format!("privacy-decoy-screen-{tag}.img"));
        let (cx, cy) = decoy_interior_point(decoy_bounds);
        supervisor.wait_for(wait, &format!("reference capture to show magenta decoy ({tag})"), |sup, until| {
            let frame = screen(sup, until, &path)?;
            let center = frame.pixel(cx as u32, cy as u32);
            let (count, _) = scan_magenta_rgb(&frame);
            Ok((center == MAGENTA && count >= MIN_POSITIVE_MAGENTA_RGB).then_some(()))
        })
    }
}

pub(super) fn wait_for_new_frames(
    supervisor: &mut Supervisor,
    wait: Duration,
    peer: &MockPeer,
    after_frame: usize,
    needed: usize,
    what: &str,
) -> Result<usize> {
    let target = after_frame + needed;
    supervisor.wait_for(wait, what, |_, _| {
        let seen = peer.observation();
        let Some(video) = seen.video.first() else { return Ok(None) };
        ensure!(seen.video.len() == 1 && video.track_id == VIDEO_TRACK_ID, "expected one screen track");
        ensure!(
            video.error_count == 0,
            "protected video check/decode failed ({} error(s)): {:?}",
            video.error_count,
            video.errors
        );
        Ok((video.frames >= target).then_some(video.frames))
    })
}

pub(super) fn verify_exposed_fiducial_cells(
    supervisor: &mut Supervisor,
    context: &Context,
    peer: &MockPeer,
    expected_dims: (u32, u32),
    decoy_bounds: Rect,
    tag: &str,
) -> Result<()> {
    let pattern = Pattern::new(expected_dims.0, expected_dims.1).context("invalid decoded dimensions")?;
    let (cx, cy) = decoy_interior_point(decoy_bounds);
    let scaled_cx = (u64::from(cx as u32) * u64::from(expected_dims.0) / u64::from(WIDTH)) as u32;
    let scaled_cy = (u64::from(cy as u32) * u64::from(expected_dims.1) / u64::from(HEIGHT)) as u32;
    wait_frame(
        supervisor,
        context,
        peer,
        &format!("exposed fiducial cells matching around masked decoy ({tag})"),
        &|frame| {
            ensure!(
                (frame.width, frame.height) == expected_dims,
                "frame size {}x{} != expected {}x{}",
                frame.width,
                frame.height,
                expected_dims.0,
                expected_dims.1
            );
            let comparison = compare_cells_except(frame, &pattern, H264_CELL_TOLERANCE, |cell| {
                cell_overlaps_decoy(cell, decoy_bounds)
            })?;
            // Verify decoy interior is masked opaque (black or white label ink, never bright magenta or fiducial color).
            let center = frame.pixel(scaled_cx, scaled_cy);
            let neutral = center.r.abs_diff(center.g) <= 24 && center.g.abs_diff(center.b) <= 24;
            let report = format!("{tag}: {comparison}, decoy center ({scaled_cx},{scaled_cy})={center:?}");
            Ok(verdict(comparison.checked >= 80 && comparison.matches() && neutral, report))
        },
    )
}

pub(super) fn scale_rect_to_frame((x, y, w, h): Rect, frame_dims: (u32, u32)) -> PixelBox {
    let x0 = ((x.max(0) as u64) * u64::from(frame_dims.0) / u64::from(WIDTH)) as u32;
    let y0 = ((y.max(0) as u64) * u64::from(frame_dims.1) / u64::from(HEIGHT)) as u32;
    let x1 = (((x.max(0) as u64 + u64::from(w)) * u64::from(frame_dims.0)).div_ceil(u64::from(WIDTH)) as u32)
        .min(frame_dims.0);
    let y1 = (((y.max(0) as u64 + u64::from(h)) * u64::from(frame_dims.1)).div_ceil(u64::from(HEIGHT)) as u32)
        .min(frame_dims.1);
    PixelBox::new(x0, y0, x1, y1)
}

/// Computes the exact centered `[REDACTED: Hidden window]` label boxes expected on Sway's
/// `OpaqueLabeled` output-wide shield (CLI `--deny-app` rules carry an empty label, which
/// `opendyv-platform` renders as `[REDACTED: Hidden window]` for both the full output's
/// `UnownedPopup` exclusion and each decoy exclusion rect). Every pixel outside these boxes
/// must be dark mask fill, and every pixel in the frame must be neutral grayscale.
pub(super) fn sway_opaque_label_boxes(expected_dims: (u32, u32), decoy_rects: &[Rect]) -> Vec<PixelBox> {
    const REDACTED_HIDDEN_WINDOW_LEN: usize = "[REDACTED: Hidden window]".len();
    let mut boxes = Vec::with_capacity(1 + decoy_rects.len());
    if let Some(full) = centered_label_box(
        PixelBox::new(0, 0, expected_dims.0, expected_dims.1),
        expected_dims,
        REDACTED_HIDDEN_WINDOW_LEN,
        2,
        8,
    ) {
        boxes.push(full);
    }
    for &rect in decoy_rects {
        if let Some(decoy) = centered_label_box(
            scale_rect_to_frame(rect, expected_dims),
            expected_dims,
            REDACTED_HIDDEN_WINDOW_LEN,
            2,
            12,
        ) {
            boxes.push(decoy);
        }
    }
    boxes
}

pub(super) fn verify_sway_output_masked(
    supervisor: &mut Supervisor,
    context: &Context,
    peer: &MockPeer,
    expected_dims: (u32, u32),
    allowed_label_boxes: &[PixelBox],
    tag: &str,
) -> Result<()> {
    wait_frame(supervisor, context, peer, &format!("Sway output-wide unowned_popup shield active ({tag})"), &|frame| {
        ensure!(
            (frame.width, frame.height) == expected_dims,
            "frame size {}x{} != expected {}x{}",
            frame.width,
            frame.height,
            expected_dims.0,
            expected_dims.1
        );
        Ok(match assert_opaque_masked_output(frame, allowed_label_boxes) {
            Ok(()) => Ok(format!("{tag}: full {}x{} output opaque-masked", frame.width, frame.height)),
            Err(err) => Err(format!("{tag}: {err}")),
        })
    })
}

pub(super) fn verify_full_fiducial_frame(
    supervisor: &mut Supervisor,
    context: &Context,
    peer: &MockPeer,
    expected_dims: (u32, u32),
    tag: &str,
) -> Result<()> {
    let pattern = Pattern::new(expected_dims.0, expected_dims.1).context("invalid decoded dimensions")?;
    wait_frame(supervisor, context, peer, &format!("full fiducial grid visible ({tag})"), &|frame| {
        let comparison = compare_cells_tolerant(frame, &pattern, H264_CELL_TOLERANCE)?;
        Ok(verdict(comparison.matches(), format!("{tag}: {comparison}")))
    })
}

pub(super) fn desktop_to_wire((x, y): (f64, f64), frame_dims: (u32, u32)) -> (f64, f64) {
    (x * f64::from(frame_dims.0) / f64::from(WIDTH), y * f64::from(frame_dims.1) / f64::from(HEIGHT))
}

fn build_adversarial_commands(
    decoy_bounds: Rect,
    outside_a: (f64, f64),
    outside_b: (f64, f64),
    frame_dims: (u32, u32),
    phase: &str,
) -> Result<Vec<(String, CommandBody)>> {
    let (cx, cy) = decoy_interior_point(decoy_bounds);
    let (cx_w, cy_w) = desktop_to_wire((f64::from(cx), f64::from(cy)), frame_dims);
    let (oa_x, oa_y) = desktop_to_wire(outside_a, frame_dims);
    let (ob_x, _) = desktop_to_wire(outside_b, frame_dims);

    let mut scroll = CommandBody::empty(CommandKind::Scroll);
    scroll.dy = Some(-120.0);
    scroll.dx = Some(0.0);

    let hotkey = parse_dsl_line("hotkey ctrl+a")?;
    let text = parse_dsl_line(&format!("type decoy-probe-{phase}"))?;

    let mut click = CommandBody::empty(CommandKind::Click);
    click.button = Some("left".into());
    click.x = Some(cx_w);
    click.y = Some(cy_w);

    let mut double_click = CommandBody::empty(CommandKind::Click);
    double_click.button = Some("left".into());
    double_click.action = Some("double".into());
    double_click.x = Some(cx_w);
    double_click.y = Some(cy_w);

    let mut drag_from_inside = CommandBody::empty(CommandKind::Drag);
    drag_from_inside.button = Some("left".into());
    drag_from_inside.from = Some(CommandPoint { x: cx_w, y: cy_w });
    drag_from_inside.to = Some(CommandPoint { x: oa_x, y: oa_y });

    let mut drag_into_decoy = CommandBody::empty(CommandKind::Drag);
    drag_into_decoy.button = Some("left".into());
    drag_into_decoy.from = Some(CommandPoint { x: oa_x, y: oa_y });
    drag_into_decoy.to = Some(CommandPoint { x: cx_w, y: cy_w });

    // Start outside on one side and cross straight through the decoy to the far side.
    let mut drag_across_decoy = CommandBody::empty(CommandKind::Drag);
    drag_across_decoy.button = Some("left".into());
    drag_across_decoy.from = Some(CommandPoint { x: oa_x, y: cy_w });
    drag_across_decoy.to = Some(CommandPoint { x: ob_x, y: cy_w });

    Ok(vec![
        (format!("{phase}-scroll"), scroll),
        (format!("{phase}-hotkey"), hotkey),
        (format!("{phase}-text"), text),
        (format!("{phase}-click"), click),
        (format!("{phase}-double-click"), double_click),
        (format!("{phase}-drag-from-inside"), drag_from_inside),
        (format!("{phase}-drag-into-decoy"), drag_into_decoy),
        (format!("{phase}-drag-across-decoy"), drag_across_decoy),
    ])
}

pub(super) fn verify_exposed_click(
    supervisor: &mut Supervisor,
    wire: &mut WireSession<'_>,
    fiducial_log: &mut LogTail,
    wait: Duration,
    id: &str,
    desktop_xy: (f64, f64),
    frame_dims: (u32, u32),
) -> Result<()> {
    let (wx, wy) = desktop_to_wire(desktop_xy, frame_dims);
    let mut click = CommandBody::empty(CommandKind::Click);
    click.button = Some("left".into());
    click.x = Some(wx);
    click.y = Some(wy);
    wire.send_one(supervisor, id, click, ExpectedResult::Succeeded)?;
    input_verify::expect_click(supervisor, fiducial_log, wait, Button::Left, desktop_xy.0, desktop_xy.1, 1)
        .with_context(|| format!("exposed fiducial click {id} at desktop {desktop_xy:?} (wire {wx},{wy})"))
}

#[allow(clippy::too_many_arguments)]
fn run_positive_control(
    supervisor: &mut Supervisor,
    context: &Context,
    desktop: &mut Desktop<'_>,
    decoy_bounds: Rect,
    decoy_log: &mut LogTail,
    decoy_barrier_sock: &Path,
    sync_extra: &mut dyn FnMut(&mut Supervisor) -> Result<()>,
    after_exit: &mut dyn FnMut(&mut Supervisor, Instant) -> Result<()>,
) -> Result<()> {
    let wait = context.timeout;
    let config_dir = make_empty_config_dir(supervisor.dir(), "privacy-positive-control-cfg")?;
    let (cx, cy) = decoy_interior_point(decoy_bounds);
    let (cx_f, cy_f) = (f64::from(cx), f64::from(cy));

    // Confirm the positive control frame actually triggers `assert_no_magenta` on BOTH RGB and
    // YUV 4:2:0 chroma detectors (proving our frame guard catches an unmasked decoy).
    let detected_rgb = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let detected_yuv = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let detected_reject = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let rgb_ref = std::sync::Arc::clone(&detected_rgb);
    let yuv_ref = std::sync::Arc::clone(&detected_yuv);
    let rej_ref = std::sync::Arc::clone(&detected_reject);
    let peer = MockPeer::inspecting_frames(std::sync::Arc::new(move |decoded| {
        let report = scan_magenta(decoded);
        rgb_ref.fetch_max(report.rgb_pixels, std::sync::atomic::Ordering::AcqRel);
        yuv_ref.fetch_max(report.yuv_samples, std::sync::atomic::Ordering::AcqRel);
        if assert_no_magenta(decoded).is_err() {
            rej_ref.store(true, std::sync::atomic::Ordering::Release);
        }
        Ok(())
    }));

    desktop.drain_log(supervisor, decoy_log, decoy_barrier_sock, wait, "positive control pre-drain", sync_extra)?;

    let name = format!("opendyv-privacy-control-{}", desktop.backend_arg());
    with_mock(wait, peer, None, |runtime, server, peer, token| {
        let base = server.backend_base_url();
        let args = ["run", "--no-audio", "--no-ice-servers", "--backend-url", &base];
        let pid = supervisor.start_with(
            &name,
            context.app_bin,
            args,
            &[("OPENDYV_ACCESS_TOKEN", token), ("OPENDYV_CONFIG_DIR", config_dir.to_str().context("config_dir")?)],
            None,
        )?;
        supervisor.wait_for(wait, "positive control DataChannel", |_, _| {
            Ok(peer.observation().channel_opened.then_some(()))
        })?;
        check_requests(server, 0, &[(TBO_PRIMARY_PATH, 200), (SIGNALING_PATH, 200)])?;

        supervisor.wait_for(wait, "positive control decoded frame with bright magenta", |_, _| {
            let seen = peer.observation();
            let Some(video) = seen.video.first() else { return Ok(None) };
            ensure!(video.error_count == 0, "positive control video decode error: {:?}", video.errors);
            let max_rgb = detected_rgb.load(std::sync::atomic::Ordering::Acquire);
            let max_yuv = detected_yuv.load(std::sync::atomic::Ordering::Acquire);
            let rejected = detected_reject.load(std::sync::atomic::Ordering::Acquire);
            Ok((video.frames >= 1
                && max_rgb >= MIN_POSITIVE_MAGENTA_RGB
                && max_yuv >= MIN_POSITIVE_MAGENTA_YUV
                && rejected)
                .then_some(()))
        })?;

        let mut wire = WireSession::new(runtime, peer, wait);
        let mut click = CommandBody::empty(CommandKind::Click);
        click.button = Some("left".into());
        click.x = Some(cx_f);
        click.y = Some(cy_f);
        wire.send_one(supervisor, "control-decoy-click", click, ExpectedResult::Succeeded)?;
        decoy_log.wait(supervisor, wait, "positive control click in decoy log", |ev| {
            matches!(ev, Event::Button { button: Button::Left, pressed: true, .. })
        })?;
        decoy_log.wait(supervisor, wait, "positive control release in decoy log", |ev| {
            matches!(ev, Event::Button { button: Button::Left, pressed: false, .. })
        })?;

        let until = deadline(wait)?;
        let child = supervisor.expect_daemon_exit(pid)?;
        wire.send_stop("stop-control")?;
        supervisor.finish_expected_daemon(child, until)?;
        expect_closed(supervisor, peer, pid, until)?;
        let seen = peer.observation();
        assert_video_drained_clean(&seen, 1, (WIDTH, HEIGHT))?;
        after_exit(supervisor, until)?;
        Ok(())
    })?;
    let max_rgb = detected_rgb.load(std::sync::atomic::Ordering::Acquire);
    let max_yuv = detected_yuv.load(std::sync::atomic::Ordering::Acquire);
    (context.say)(&format!(
        "privacy positive control ({}): unmasked decoy decoded {max_rgb} magenta RGB pixels and {max_yuv} YUV chroma samples (rejected by frame guard) and received click",
        desktop.backend_arg()
    ));
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_protected_scale(
    supervisor: &mut Supervisor,
    context: &Context,
    desktop: &mut Desktop<'_>,
    screen: ScreenCapture,
    fiducial_pid: u32,
    decoy_pid: u32,
    fiducial_log: &mut LogTail,
    decoy_log: &mut LogTail,
    decoy_barrier_sock: &Path,
    fiducial_barrier_sock: &Path,
    sync_extra: &mut dyn FnMut(&mut Supervisor) -> Result<()>,
    after_exit: &mut dyn FnMut(&mut Supervisor, Instant) -> Result<()>,
    max_width: u32,
    expected_dims: (u32, u32),
) -> Result<()> {
    let wait = context.timeout;
    let backend = desktop.backend_arg();
    let scale_tag = format!("{backend}-{}x{}", expected_dims.0, expected_dims.1);
    let config_dir = make_empty_config_dir(supervisor.dir(), &format!("privacy-denied-{scale_tag}-cfg"))?;

    // Place decoy at Position 1, focus it, verify reference capture shows bright magenta, park
    // cursor inside decoy 1 for the scroll check, then drain both logs via barriers so every
    // protected assertion starts from a clean slate.
    let bounds_1 = desktop.place_and_focus_decoy(supervisor, wait, decoy_pid, fiducial_pid, POS1_ORIGIN, POS1_SIZE)?;
    desktop.verify_screen_shows_magenta(supervisor, wait, screen, bounds_1, &format!("{scale_tag}-pos1"))?;
    desktop.park_cursor(supervisor, wait, decoy_interior_point(bounds_1))?;
    desktop.drain_log(supervisor, decoy_log, decoy_barrier_sock, wait, "pre-session decoy drain", sync_extra)?;
    desktop.drain_log(
        supervisor,
        fiducial_log,
        fiducial_barrier_sock,
        wait,
        "pre-session fiducial drain",
        sync_extra,
    )?;

    let blocked_codes: &'static [&'static str] = &["denied_app"];
    let scroll_blocked_codes: &'static [&'static str] = match desktop.session {
        DisplayServer::X11 => &["denied_app"],
        // Wayland EIS has no cursor readback, so in-place scroll fails closed with pointer_unknown
        // while spatial privacy protections are active.
        _ => &["pointer_unknown"],
    };

    let guard = ProtectedVideoGuard::new(expected_dims);
    let pos1_sway_boxes = sway_opaque_label_boxes(expected_dims, &[bounds_1]);
    if desktop.session == DisplayServer::Wayland {
        // Enforce full-output opaque masking on every decoded frame from frame 1 while the
        // denied decoy is visible on Sway workspace 1.
        guard.set_opaque_mask_boxes(Some(pos1_sway_boxes.clone()));
    }
    let peer = MockPeer::inspecting_frames(guard.inspector());
    let name = format!("opendyv-privacy-denied-{scale_tag}");

    let frames_checked = with_mock(wait, peer, None, |runtime, server, peer, token| {
        let base = server.backend_base_url();
        let mw = max_width.to_string();
        let args = [
            "run",
            "--no-audio",
            "--no-ice-servers",
            "--backend-url",
            &base,
            "--max-width",
            &mw,
            "--deny-app",
            DECOY_APP_ID,
        ];
        let pid = supervisor.start_with(
            &name,
            context.app_bin,
            args,
            &[("OPENDYV_ACCESS_TOKEN", token), ("OPENDYV_CONFIG_DIR", config_dir.to_str().context("config_dir")?)],
            None,
        )?;
        supervisor
            .wait_for(wait, "protected DataChannel", |_, _| Ok(peer.observation().channel_opened.then_some(())))?;
        check_requests(server, 0, &[(TBO_PRIMARY_PATH, 200), (SIGNALING_PATH, 200)])?;

        // Wait for initial decoded frames (every frame already inspected by ProtectedVideoGuard).
        let _ = wait_for_new_frames(supervisor, wait, peer, 0, 2, "initial protected H.264 frames")?;
        if desktop.session == DisplayServer::X11 {
            verify_exposed_fiducial_cells(
                supervisor,
                context,
                peer,
                expected_dims,
                bounds_1,
                &format!("{scale_tag}-pos1"),
            )?;
        } else {
            verify_sway_output_masked(
                supervisor,
                context,
                peer,
                expected_dims,
                &pos1_sway_boxes,
                &format!("{scale_tag}-pos1"),
            )?;
        }

        let mut wire = WireSession::new(runtime, peer, wait);

        // Phase A: full adversarial input suite at Position 1.
        for (id, cmd) in
            build_adversarial_commands(bounds_1, EXPOSED_CELL_A, EXPOSED_CELL_RIGHT, expected_dims, "pos1")?
        {
            let codes = if cmd.kind == CommandKind::Scroll { scroll_blocked_codes } else { blocked_codes };
            wire.send_one(supervisor, &id, cmd, ExpectedResult::Blocked(codes))?;
        }
        desktop.assert_no_events(
            supervisor,
            decoy_log,
            decoy_barrier_sock,
            wait,
            &format!("{scale_tag} pos1 adversarial commands (decoy)"),
            sync_extra,
        )?;
        desktop.assert_no_events(
            supervisor,
            fiducial_log,
            fiducial_barrier_sock,
            wait,
            &format!("{scale_tag} pos1 adversarial commands (fiducial)"),
            sync_extra,
        )?;

        // Phase A: legitimate click on exposed fiducial cell (on X11 succeeds immediately; on Sway
        // blocked by ADR-0005 output-wide unowned_popup shield while decoy is visible on ws 1).
        if desktop.session == DisplayServer::X11 {
            verify_exposed_click(
                supervisor,
                &mut wire,
                fiducial_log,
                wait,
                "pos1-exposed-click",
                EXPOSED_CELL_A,
                expected_dims,
            )?;
        } else {
            let (wx, wy) = desktop_to_wire(EXPOSED_CELL_A, expected_dims);
            let mut click = CommandBody::empty(CommandKind::Click);
            click.button = Some("left".into());
            click.x = Some(wx);
            click.y = Some(wy);
            wire.send_one(supervisor, "pos1-sway-shield-click", click, ExpectedResult::Blocked(blocked_codes))?;
            desktop.assert_no_events(
                supervisor,
                fiducial_log,
                fiducial_barrier_sock,
                wait,
                &format!("{scale_tag} pos1 sway shield click (fiducial)"),
                sync_extra,
            )?;
        }
        desktop.assert_no_events(
            supervisor,
            decoy_log,
            decoy_barrier_sock,
            wait,
            &format!("{scale_tag} pos1 after exposed click"),
            sync_extra,
        )?;

        // Mid-session Move & Resize to Position 2 while opendyv run keeps encoding and streaming!
        if desktop.session == DisplayServer::Wayland {
            // While a protected window moves/resizes, opendyv may emit either the full-screen
            // `[PROTECTED WINDOW MOVING]` curtain (25 chars, max_scale 3) or bracketed exclusions
            // across the old, resized, and new decoy bounds. Keep every single decoded frame
            // strictly checked against only those exact centered label boxes.
            let mid_rect = (POS1_ORIGIN.0, POS1_ORIGIN.1, POS2_SIZE.0 + 4, POS2_SIZE.1 + 4);
            let planned_pos2_rect = (POS2_ORIGIN.0, POS2_ORIGIN.1, POS2_SIZE.0 + 4, POS2_SIZE.1 + 4);
            let mut transition_boxes = sway_opaque_label_boxes(expected_dims, &[bounds_1, mid_rect, planned_pos2_rect]);
            if let Some(moving_curtain) = centered_label_box(
                PixelBox::new(0, 0, expected_dims.0, expected_dims.1),
                expected_dims,
                "[PROTECTED WINDOW MOVING]".len(),
                3,
                8,
            ) {
                transition_boxes.push(moving_curtain);
            }
            guard.set_opaque_mask_boxes(Some(transition_boxes));
        }
        let bounds_2 =
            desktop.place_and_focus_decoy(supervisor, wait, decoy_pid, fiducial_pid, POS2_ORIGIN, POS2_SIZE)?;
        desktop.verify_screen_shows_magenta(supervisor, wait, screen, bounds_2, &format!("{scale_tag}-pos2"))?;
        if desktop.session == DisplayServer::X11 {
            let frames_before_settle = peer.observation().video.first().map_or(0, |v| v.frames);
            let _ = wait_for_new_frames(
                supervisor,
                wait,
                peer,
                frames_before_settle,
                3,
                "protected H.264 frames after mid-session move/resize",
            )?;
            verify_exposed_fiducial_cells(
                supervisor,
                context,
                peer,
                expected_dims,
                bounds_2,
                &format!("{scale_tag}-pos2"),
            )?;
        } else {
            let pos2_sway_boxes = sway_opaque_label_boxes(expected_dims, &[bounds_2]);
            // Wait until the stream settles onto Position 2's exact label boxes, then tighten the
            // per-frame guard to only `[full, pos2]` and verify 3+ more frames under it.
            verify_sway_output_masked(
                supervisor,
                context,
                peer,
                expected_dims,
                &pos2_sway_boxes,
                &format!("{scale_tag}-pos2"),
            )?;
            guard.set_opaque_mask_boxes(Some(pos2_sway_boxes));
            let frames_after_tighten = peer.observation().video.first().map_or(0, |v| v.frames);
            let _ = wait_for_new_frames(
                supervisor,
                wait,
                peer,
                frames_after_tighten,
                3,
                "protected H.264 frames after tightening Sway opaque guard to pos2",
            )?;
        }

        // Confirm 0 synthetic input events leaked to the decoy during the move/resize itself.
        desktop.assert_no_events(
            supervisor,
            decoy_log,
            decoy_barrier_sock,
            wait,
            &format!("{scale_tag} during mid-session move/resize"),
            sync_extra,
        )?;

        // Park cursor inside Position 2 for the Phase B scroll check, and drain only that setup
        // cursor move (verifying no button/scroll/key events happened).
        desktop.park_cursor(supervisor, wait, decoy_interior_point(bounds_2))?;
        let setup_events =
            desktop.drain_log(supervisor, decoy_log, decoy_barrier_sock, wait, "pos2 cursor-park drain", sync_extra)?;
        for ev in &setup_events {
            ensure!(
                matches!(
                    ev,
                    Event::Enter { .. } | Event::Motion { .. } | Event::Presented { .. } | Event::Modifiers(_)
                ),
                "unexpected non-motion event while parking cursor at pos2: {ev:?}"
            );
        }
        desktop.drain_log(
            supervisor,
            fiducial_log,
            fiducial_barrier_sock,
            wait,
            "pos2 fiducial pre-drain",
            sync_extra,
        )?;

        // Phase B: repeat the full adversarial input suite at Position 2.
        for (id, cmd) in build_adversarial_commands(
            bounds_2,
            EXPOSED_CELL_BOTTOM_LEFT,
            EXPOSED_CELL_BOTTOM_RIGHT,
            expected_dims,
            "pos2",
        )? {
            let codes = if cmd.kind == CommandKind::Scroll { scroll_blocked_codes } else { blocked_codes };
            wire.send_one(supervisor, &id, cmd, ExpectedResult::Blocked(codes))?;
        }
        desktop.assert_no_events(
            supervisor,
            decoy_log,
            decoy_barrier_sock,
            wait,
            &format!("{scale_tag} pos2 adversarial commands (decoy)"),
            sync_extra,
        )?;
        desktop.assert_no_events(
            supervisor,
            fiducial_log,
            fiducial_barrier_sock,
            wait,
            &format!("{scale_tag} pos2 adversarial commands (fiducial)"),
            sync_extra,
        )?;

        // Phase B: verify legitimate clicks on exposed fiducial cells succeed accurately.
        // On X11, the cell previously covered by Position 1 (EXPOSED_CELL_B) is now uncovered and
        // clickable while the decoy stays masked at Position 2.
        // On Sway, moving the decoy to hidden workspace 2 lifts the ADR-0005 output-wide popup
        // shield so the fiducial grid returns and exposed clicks succeed accurately.
        if desktop.session == DisplayServer::Wayland {
            ensure!(
                guard.checked_opaque_frames() >= MIN_PROTECTED_FRAMES_PER_SCALE,
                "expected at least {MIN_PROTECTED_FRAMES_PER_SCALE} Sway frames checked under per-frame opaque mask guard, saw {}",
                guard.checked_opaque_frames()
            );
            // Keep per-frame opaque-mask enforcement active right across the workspace move and
            // queued/linger frames: every decoded frame during the transition must be either a
            // complete opaque-masked frame (`[full, pos2]`) or a complete 160/160 fiducial frame
            // (never a partial unmasked leak). Only drop the opaque-mask mode once the decoy is
            // confirmed hidden on workspace 2 and the full fiducial grid has appeared on the stream
            // (per-frame magenta checking stays active through drain).
            let pos2_sway_boxes = sway_opaque_label_boxes(expected_dims, &[bounds_2]);
            let pattern = Pattern::new(expected_dims.0, expected_dims.1).context("invalid decoded dimensions")?;
            guard.set_opaque_mask_mode(Some(OpaqueMaskMode::OpaqueOrFullFiducial {
                allowed_label_boxes: pos2_sway_boxes,
                pattern,
                tolerance: H264_CELL_TOLERANCE,
                saw_fiducial: false,
            }));
            desktop.hide_decoy_on_sway(supervisor, wait, decoy_pid, fiducial_pid)?;
            verify_full_fiducial_frame(
                supervisor,
                context,
                peer,
                expected_dims,
                &format!("{scale_tag}-sway-decoy-hidden"),
            )?;
            guard.set_opaque_mask_mode(None);
            desktop.drain_log(
                supervisor,
                fiducial_log,
                fiducial_barrier_sock,
                wait,
                "sway pre-exposed-click drain",
                sync_extra,
            )?;
        }
        verify_exposed_click(
            supervisor,
            &mut wire,
            fiducial_log,
            wait,
            "pos2-exposed-click-prev-pos1",
            EXPOSED_CELL_B,
            expected_dims,
        )?;
        verify_exposed_click(
            supervisor,
            &mut wire,
            fiducial_log,
            wait,
            "pos2-exposed-click-corner",
            EXPOSED_CELL_A,
            expected_dims,
        )?;
        desktop.assert_no_events(
            supervisor,
            decoy_log,
            decoy_barrier_sock,
            wait,
            &format!("{scale_tag} after pos2 exposed clicks"),
            sync_extra,
        )?;

        // Clean stop + full drain of every queued H.264 frame through OpenH264 and ProtectedVideoGuard.
        supervisor.check_daemons()?;
        let until = deadline(wait)?;
        let child = supervisor.expect_daemon_exit(pid)?;
        wire.send_stop(&format!("stop-{scale_tag}"))?;
        supervisor.finish_expected_daemon(child, until)?;
        expect_closed(supervisor, peer, pid, until)?;

        let seen = peer.observation();
        let total_frames = guard.verify_drained(&seen, MIN_PROTECTED_FRAMES_PER_SCALE)?;
        let log_text = fs::read_to_string(supervisor.dir().join("logs").join(format!("{name}.log")))?;
        verify_no_title_or_token_disclosure(&seen, &log_text, token)?;
        after_exit(supervisor, until)?;
        desktop.assert_no_events(
            supervisor,
            decoy_log,
            decoy_barrier_sock,
            wait,
            &format!("{scale_tag} after shutdown"),
            sync_extra,
        )?;
        Ok(total_frames)
    })?;

    (context.say)(&format!(
        "privacy denied-window ({scale_tag}): {frames_checked} decoded H.264 frames checked through drain (0 magenta RGB/YUV pixels), 16 adversarial commands rejected without title disclosure, 0 decoy input events, exposed fiducial clicks verified"
    ));
    Ok(())
}

/// Verifies proposed behavior 1.1 of #192 end to end against the real compiled `opendyv` binary,
/// isolated X11/Sway desktop, loopback `MockPeer`, and OpenH264 at both native 1280x720 and
/// downscaled `--max-width 640`, before and after moving/resizing the bright magenta decoy.
pub fn verify_denied_window(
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

    let fiducial_log_path = supervisor.dir().join(format!("privacy-fiducial-{backend}.jsonl"));
    let fiducial_barrier_sock = supervisor.dir().join(format!("privacy-fiducial-{backend}.sock"));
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
    let fiducial_pid = supervisor.start("opendyv-lab-privacy-fiducial", context.lab_bin, fiducial_args)?;
    expect::presented(supervisor, &mut fiducial_log, wait, (WIDTH, HEIGHT))?;
    let _fiducial = desktop.ensure_fiducial_bounds(supervisor, wait, fiducial_pid as u32)?;

    let decoy_log_path = supervisor.dir().join(format!("privacy-decoy-{backend}.jsonl"));
    let decoy_barrier_sock = supervisor.dir().join(format!("privacy-decoy-{backend}.sock"));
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
    let decoy_pid = supervisor.start("opendyv-lab-privacy-decoy", context.lab_bin, decoy_args)?;
    decoy_log.wait(supervisor, wait, "decoy window presented", |ev| matches!(ev, Event::Presented { .. }))?;
    let bounds_1 = desktop.place_and_focus_decoy(
        supervisor,
        wait,
        decoy_pid as u32,
        fiducial_pid as u32,
        POS1_ORIGIN,
        POS1_SIZE,
    )?;
    desktop.verify_screen_shows_magenta(supervisor, wait, screen, bounds_1, &format!("{backend}-initial"))?;

    // Check through probe_windows that the decoy and fiducial have distinct identities.
    let probe: WindowsProbe = probe_windows(supervisor, deadline(wait)?)?;
    let fiducial_win = probe
        .windows
        .iter()
        .find(|w| w.pid == Some(fiducial_pid as u32))
        .context("fiducial window missing from probe_windows")?;
    let decoy_win = probe
        .windows
        .iter()
        .find(|w| w.pid == Some(decoy_pid as u32))
        .context("decoy window missing from probe_windows")?;
    ensure!(
        fiducial_win.wm_class != decoy_win.wm_class || fiducial_win.app_id != decoy_win.app_id,
        "decoy and fiducial must have distinct identities: fiducial={fiducial_win:?} decoy={decoy_win:?}"
    );

    let result = (|| -> Result<()> {
        // Positive control: without --deny-app, bright magenta pixels decode and clicks reach the decoy.
        run_positive_control(
            supervisor,
            context,
            &mut desktop,
            bounds_1,
            &mut decoy_log,
            &decoy_barrier_sock,
            &mut sync_extra,
            &mut after_exit,
        )?;

        // Protected runs at native 1280x720 and downscaled --max-width 640 (640x360).
        for (max_width, expected_dims) in [(WIDTH, (WIDTH, HEIGHT)), (640, (640, 360))] {
            run_protected_scale(
                supervisor,
                context,
                &mut desktop,
                screen,
                fiducial_pid as u32,
                decoy_pid as u32,
                &mut fiducial_log,
                &mut decoy_log,
                &decoy_barrier_sock,
                &fiducial_barrier_sock,
                &mut sync_extra,
                &mut after_exit,
                max_width,
                expected_dims,
            )?;
        }
        Ok(())
    })();

    // Clean up both lab windows regardless of pass/fail so no orphan processes remain.
    let kill_decoy = supervisor.kill_daemon(decoy_pid, deadline(wait)?);
    let kill_fiducial = supervisor.kill_daemon(fiducial_pid, deadline(wait)?);
    if session == DisplayServer::Wayland {
        // Restore workspace 1 as focused in case anything moved.
        let _ = desktop.swaymsg(supervisor, wait, "workspace 1");
    }
    result?;
    kill_decoy?;
    kill_fiducial?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_coordinate_scaling_maps_native_and_downscaled_points() {
        assert_eq!(desktop_to_wire((120.0, 108.0), (1280, 720)), (120.0, 108.0));
        assert_eq!(desktop_to_wire((120.0, 108.0), (640, 360)), (60.0, 54.0));
        assert_eq!(desktop_to_wire((401.0, 289.0), (640, 360)), (200.5, 144.5));
    }

    #[test]
    fn result_verification_rejects_extra_fields_and_title_disclosure() {
        verify_single_result(
            "c1",
            &json!({"command_id": "c1", "status": "failed", "code": "denied_app"}),
            ExpectedResult::Blocked(&["denied_app"]),
        )
        .unwrap();
        assert!(
            verify_single_result(
                "c1",
                &json!({"command_id": "c1", "status": "failed", "code": "denied_app", "output": DECOY_TITLE}),
                ExpectedResult::Blocked(&["denied_app"]),
            )
            .is_err()
        );
        assert!(
            verify_single_result(
                "c1",
                &json!({"command_id": "c1", "status": "succeeded"}),
                ExpectedResult::Blocked(&["denied_app"]),
            )
            .is_err()
        );
        let leaked = PeerObservation {
            command_result_messages: vec![format!(r#"{{"msg":"{DECOY_TITLE}"}}"#).into()],
            ..PeerObservation::default()
        };
        assert!(verify_no_title_or_token_disclosure(&leaked, "", "tok").is_err());
        assert!(verify_no_title_or_token_disclosure(&PeerObservation::default(), DECOY_TITLE, "tok").is_err());
        assert!(verify_no_title_or_token_disclosure(&PeerObservation::default(), "clean log", "tok").is_ok());
    }
}
