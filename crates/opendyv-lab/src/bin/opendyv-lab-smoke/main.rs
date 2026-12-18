#[cfg(target_os = "linux")]
mod capture;
#[cfg(target_os = "linux")]
mod e2e;
#[cfg(target_os = "linux")]
mod expect;
#[cfg(target_os = "linux")]
mod gnome;
#[cfg(target_os = "linux")]
mod gui;
#[cfg(target_os = "linux")]
mod input_verify;
#[cfg(target_os = "linux")]
mod picker;
#[cfg(target_os = "linux")]
mod screen_tools;
#[cfg(target_os = "linux")]
mod supervisor;
#[cfg(target_os = "linux")]
mod sway_windows;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "linux")]
mod windows;
#[cfg(target_os = "linux")]
mod x11;

#[cfg(all(test, target_os = "linux"))]
struct TestDir(std::path::PathBuf);

#[cfg(all(test, target_os = "linux"))]
impl TestDir {
    fn new() -> Self {
        let mut template = *b"/tmp/odv-test-XXXXXX\0";
        // SAFETY: mkdtemp replaces the six trailing Xs in this writable, NUL-terminated template.
        let path = unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) };
        assert!(!path.is_null(), "mkdtemp: {}", std::io::Error::last_os_error());
        Self(std::str::from_utf8(&template[..template.len() - 1]).unwrap().into())
    }
}

#[cfg(all(test, target_os = "linux"))]
impl std::ops::Deref for TestDir {
    type Target = std::path::Path;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(all(test, target_os = "linux"))]
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("opendyv-lab-smoke runs only on Linux");
    std::process::ExitCode::from(2)
}

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    linux::main()
}

#[cfg(target_os = "linux")]
pub use linux::{
    CaptureProbe, Context, DisplayProbe, H264_CELL_TOLERANCE, HEIGHT, WIDTH, check_capture, probe_capture,
    probe_capture_error, probe_capture_paced, probe_capture_without_shm, probe_displays,
};

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::fs::{self, DirBuilder};
    use std::io::{self, Read as _, Write as _};
    use std::os::fd::{AsFd, AsRawFd};
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt};
    use std::os::unix::process::CommandExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{ExitCode, Stdio};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use anyhow::{Context as _, Result, bail};
    use clap::{Parser, ValueEnum};
    use opendyv_lab::fiducial::Pattern;
    use opendyv_platform::capture::PipeWireStreamIdentity;
    use opendyv_platform::{
        DisplayCoordinateSpace, DisplayInfo, DisplayServer, H264ScreenCapturer, InputBackendKind,
        detect_display_server, inspect_annex_b_frame, list_displays_detailed,
    };
    use openh264::decoder::Decoder;
    use openh264::formats::YUVSource;
    use serde::{Deserialize, Serialize};

    use crate::capture::{Comparison, Frame, compare, compare_cells_tolerant};
    use crate::supervisor::{self, Interrupted, Supervisor, pause};
    use crate::{gnome, wayland, x11};

    pub const WIDTH: u32 = 1280;
    pub const HEIGHT: u32 = 720;
    const CAPTURE_RETRY: Duration = Duration::from_millis(250);
    pub const H264_CELL_TOLERANCE: u8 = 32;
    const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

    #[derive(Debug, Parser)]
    #[command(
        name = "opendyv-lab-smoke",
        about = "Start an isolated X11, headless Wayland, GNOME, ghost or fork session, check the GUI, capture and input"
    )]
    struct Args {
        #[arg(value_enum)]
        session: Session,

        #[arg(long, help = "opendyv-lab binary to test [default: the one next to this program]")]
        lab_bin: Option<PathBuf>,

        #[arg(long, help = "opendyv CLI binary to test [default: the one next to this program]")]
        app_bin: Option<PathBuf>,

        #[arg(long, help = "Keep the work directory (logs, captures, JSONL) after a pass")]
        keep: bool,

        #[arg(long, default_value_t = 20, help = "Seconds to wait for each step")]
        timeout: u64,

        #[arg(long, hide = true, default_value_t = WIDTH)]
        max_width: u32,

        #[arg(long, hide = true, default_value_t = 2)]
        fps: u32,

        #[arg(long, hide = true, default_value_t = 5)]
        frames: usize,

        #[arg(long, hide = true)]
        expect_error: bool,

        #[arg(long, hide = true)]
        no_shm: bool,

        #[arg(long, hide = true, default_value_t = 0)]
        pace_ms: u64,

        #[arg(long, hide = true)]
        control_socket: Option<PathBuf>,

        #[arg(long, hide = true)]
        dry_run: bool,

        #[arg(long, hide = true)]
        force_backend: Option<String>,

        #[arg(long, hide = true)]
        fixture_out: Option<PathBuf>,

        #[arg(long, hide = true)]
        fixture_wm: bool,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
    enum Session {
        X11,
        Wayland,
        Gnome,
        Ghost,
        Fork,
        #[value(name = "probe-displays", hide = true)]
        ProbeDisplays,
        #[value(name = "probe-capture", hide = true)]
        ProbeCapture,
        #[value(name = "probe-input", hide = true)]
        ProbeInput,
        #[value(name = "probe-diagnostics", hide = true)]
        ProbeDiagnostics,
        #[value(name = "probe-windows", hide = true)]
        ProbeWindows,
        #[value(name = "window-fixture", hide = true)]
        WindowFixture,
        #[value(name = "sway-window-fixture", hide = true)]
        SwayWindowFixture,
        #[value(name = "picker-x11-fixture", hide = true)]
        PickerX11Fixture,
        #[value(name = "picker-sway-fixture", hide = true)]
        PickerSwayFixture,
        #[value(name = "probe-x11-grabs", hide = true)]
        ProbeX11Grabs,
        #[value(name = "probe-overlay", hide = true)]
        ProbeOverlay,
        #[value(name = "probe-screen-tools", hide = true)]
        ProbeScreenTools,
        #[value(name = "live-mask-guard", hide = true)]
        LiveMaskGuard,
    }

    impl Session {
        fn name(self) -> &'static str {
            match self {
                Session::X11 => "x11",
                Session::Wayland => "wayland",
                Session::Gnome => "gnome",
                Session::Ghost => "ghost",
                Session::Fork => "fork",
                Session::ProbeDisplays => "probe-displays",
                Session::ProbeCapture => "probe-capture",
                Session::ProbeInput => "probe-input",
                Session::ProbeDiagnostics => "probe-diagnostics",
                Session::ProbeWindows => "probe-windows",
                Session::WindowFixture => "window-fixture",
                Session::SwayWindowFixture => "sway-window-fixture",
                Session::PickerX11Fixture => "picker-x11-fixture",
                Session::PickerSwayFixture => "picker-sway-fixture",
                Session::ProbeX11Grabs => "probe-x11-grabs",
                Session::ProbeOverlay => "probe-overlay",
                Session::ProbeScreenTools => "probe-screen-tools",
                Session::LiveMaskGuard => "live-mask-guard",
            }
        }

        fn tools(self) -> &'static [&'static str] {
            match self {
                Session::X11 => x11::TOOLS,
                Session::Wayland | Session::Ghost | Session::Fork => wayland::TOOLS,
                Session::Gnome => gnome::TOOLS,
                Session::ProbeDisplays
                | Session::ProbeCapture
                | Session::ProbeInput
                | Session::ProbeDiagnostics
                | Session::ProbeWindows
                | Session::WindowFixture
                | Session::SwayWindowFixture
                | Session::PickerX11Fixture
                | Session::PickerSwayFixture
                | Session::ProbeX11Grabs
                | Session::ProbeOverlay
                | Session::ProbeScreenTools
                | Session::LiveMaskGuard => &[],
            }
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct DisplayProbe {
        pub display_server: DisplayServer,
        pub coordinate_space: DisplayCoordinateSpace,
        pub displays: Vec<DisplayInfo>,
        pub primary: DisplayInfo,
        pub geometry_authoritative: bool,
        pub portal_input_authoritative: bool,
    }

    pub fn probe_displays(supervisor: &mut Supervisor, until: Instant) -> Result<DisplayProbe> {
        let exe = std::env::current_exe().context("cannot locate opendyv-lab-smoke for display probe")?;
        let output = supervisor.run_named("probe-displays", exe, ["probe-displays"], until)?;
        serde_json::from_slice(&output.stdout).context("cannot parse display probe JSON")
    }

    fn run_probe_displays() -> ExitCode {
        let display_server = detect_display_server();
        let discovery = match list_displays_detailed() {
            Ok(discovery) => discovery,
            Err(err) => {
                eprintln!("list_displays_detailed failed: {err}");
                return ExitCode::FAILURE;
            }
        };
        let primary = match discovery.primary_display() {
            Ok(primary) => primary,
            Err(err) => {
                eprintln!("primary_display failed: {err}");
                return ExitCode::FAILURE;
            }
        };
        let portal_input_authoritative =
            discovery.primary_for_input_backend(InputBackendKind::LinuxWaylandPortal).is_ok();
        let probe = DisplayProbe {
            display_server,
            coordinate_space: discovery.coordinate_space,
            displays: discovery.displays,
            primary,
            geometry_authoritative: discovery.geometry_authoritative,
            portal_input_authoritative,
        };
        if let Err(err) = serde_json::to_writer(io::stdout(), &probe) {
            eprintln!("cannot serialize display probe: {err}");
            return ExitCode::FAILURE;
        }
        ExitCode::SUCCESS
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct CaptureProbe {
        pub backend: String,
        pub display: DisplayInfo,
        pub coordinate_space: DisplayCoordinateSpace,
        pub encoded_width: u32,
        pub encoded_height: u32,
        pub decoded_width: u32,
        pub decoded_height: u32,
        pub frames_captured: usize,
        pub frames_decoded: usize,
        pub frames_compared: usize,
        pub keyframe_indices: Vec<usize>,
        pub independent_keyframe_decodes: usize,
        pub sps_profile_idc: u8,
        pub sps_constraint_flags: u8,
        pub sps_level_idc: u8,
        pub cells_checked: u32,
        pub cells_mismatched: u32,
        pub max_channel_delta: u8,
        pub comparison_summary: String,
        pub source_frames_received: Option<u64>,
        pub source_frames_delta: Option<u64>,
        pub late_source_frames_delta: Option<u64>,
        pub intervals_with_source_progress: Option<usize>,
        pub active_pipewire_graph_observed: Option<bool>,
        pub teardown_verified: Option<bool>,
        pub remaining_pipewire_streams: Option<usize>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct CaptureErrorProbe {
        error: String,
    }

    pub fn probe_capture(
        supervisor: &mut Supervisor,
        max_width: u32,
        fps: u32,
        frames: usize,
        until: Instant,
    ) -> Result<CaptureProbe> {
        probe_capture_inner(supervisor, max_width, fps, frames, false, 0, until)
    }

    pub fn probe_capture_paced(
        supervisor: &mut Supervisor,
        max_width: u32,
        fps: u32,
        frames: usize,
        pace_ms: u64,
        until: Instant,
    ) -> Result<CaptureProbe> {
        probe_capture_inner(supervisor, max_width, fps, frames, false, pace_ms, until)
    }

    pub fn probe_capture_without_shm(
        supervisor: &mut Supervisor,
        max_width: u32,
        fps: u32,
        frames: usize,
        until: Instant,
    ) -> Result<CaptureProbe> {
        probe_capture_inner(supervisor, max_width, fps, frames, true, 0, until)
    }

    fn probe_capture_inner(
        supervisor: &mut Supervisor,
        max_width: u32,
        fps: u32,
        frames: usize,
        no_shm: bool,
        pace_ms: u64,
        until: Instant,
    ) -> Result<CaptureProbe> {
        let exe = std::env::current_exe().context("cannot locate opendyv-lab-smoke for capture probe")?;
        let mw = max_width.to_string();
        let fps_s = fps.to_string();
        let frames_s = frames.to_string();
        let pace_s = pace_ms.to_string();
        let mut args =
            vec!["probe-capture", "--max-width", &mw, "--fps", &fps_s, "--frames", &frames_s, "--pace-ms", &pace_s];
        if no_shm {
            args.push("--no-shm");
        }
        let output = supervisor.run_named("probe-capture", exe, args, until)?;
        serde_json::from_slice(&output.stdout).context("cannot parse capture probe JSON")
    }

    pub fn probe_capture_error(supervisor: &mut Supervisor, until: Instant) -> Result<String> {
        let exe = std::env::current_exe().context("cannot locate opendyv-lab-smoke for capture error probe")?;
        let output = supervisor.run_named("probe-capture", exe, ["probe-capture", "--expect-error"], until)?;
        let parsed: CaptureErrorProbe =
            serde_json::from_slice(&output.stdout).context("cannot parse capture error probe JSON")?;
        Ok(parsed.error)
    }

    fn run_probe_capture(args: &Args) -> ExitCode {
        if args.expect_error {
            match H264ScreenCapturer::open_primary(args.max_width, args.fps) {
                Ok(_) => {
                    eprintln!("expected H264ScreenCapturer::open_primary to fail, but it succeeded");
                    return ExitCode::FAILURE;
                }
                Err(err) => {
                    let payload = CaptureErrorProbe { error: err.to_string() };
                    if let Err(ser) = serde_json::to_writer(io::stdout(), &payload) {
                        eprintln!("cannot serialize capture error probe: {ser}");
                        return ExitCode::FAILURE;
                    }
                    return ExitCode::SUCCESS;
                }
            }
        }

        let open_result = if args.no_shm {
            H264ScreenCapturer::open_primary_without_shm(args.max_width, args.fps)
        } else {
            H264ScreenCapturer::open_primary(args.max_width, args.fps)
        };
        let mut capturer = match open_result {
            Ok(capturer) => capturer,
            Err(err) => {
                eprintln!("H264ScreenCapturer open failed: {err}");
                return ExitCode::FAILURE;
            }
        };
        let initial_backend = capturer.backend_name().to_owned();
        let observed_pipewire_graph = if initial_backend == "wayland-pipewire" {
            let Some(identity) = capturer.pipewire_stream_identity() else {
                eprintln!("wayland-pipewire capturer did not report a PipeWire stream identity");
                capturer.stop();
                return ExitCode::FAILURE;
            };
            match wait_for_active_pipewire_graph(&identity, Duration::from_secs(2)) {
                Ok(Some(observed)) => Some(observed),
                Ok(None) => {
                    eprintln!(
                        "pw-dump did not observe active portal producer, consumer, and link for {identity:?} \
                         while Wayland capture was running"
                    );
                    capturer.stop();
                    return ExitCode::FAILURE;
                }
                Err(err) => {
                    eprintln!("pw-dump active graph check failed: {err}");
                    capturer.stop();
                    return ExitCode::FAILURE;
                }
            }
        } else {
            None
        };
        let active_pipewire_graph_observed = observed_pipewire_graph.as_ref().map(|_| true);
        let initial_source_frames = capturer.source_frames_received();
        let display = capturer.display().clone();
        let coordinate_space = capturer.coordinate_space();
        let (encoded_width, encoded_height) = capturer.dimensions();

        let mut decoder = match Decoder::new() {
            Ok(decoder) => decoder,
            Err(err) => {
                eprintln!("OpenH264 Decoder::new failed: {err}");
                return ExitCode::FAILURE;
            }
        };

        let frame_count = args.frames.max(1);
        let mut keyframe_indices = Vec::new();
        let mut independent_keyframe_decodes = 0usize;
        let mut sps_info = None;
        let mut frames_decoded = 0usize;
        let mut frames_compared = 0usize;
        let mut decoded_dims = (0u32, 0u32);
        let mut worst_comparison = None;
        let mut sample_source_frames = Vec::with_capacity(frame_count);

        for idx in 0..frame_count {
            let encoded = match capturer.capture_and_encode() {
                Ok(frame) => frame,
                Err(err) => {
                    eprintln!("capture_and_encode failed on frame {idx}: {err}");
                    return ExitCode::FAILURE;
                }
            };
            if let Some(seq) = capturer.source_frames_received() {
                sample_source_frames.push(seq);
            }
            if capturer.backend_name() != initial_backend {
                eprintln!(
                    "capture backend changed on frame {idx} from {initial_backend:?} to {:?}",
                    capturer.backend_name()
                );
                return ExitCode::FAILURE;
            }
            if (encoded.width, encoded.height) != (encoded_width, encoded_height) {
                eprintln!(
                    "frame {idx} encoded dimensions {}x{} differed from expected {}x{}",
                    encoded.width, encoded.height, encoded_width, encoded_height
                );
                return ExitCode::FAILURE;
            }

            let nal_info = inspect_annex_b_frame(&encoded.annex_b);
            if encoded.is_keyframe != nal_info.has_idr {
                eprintln!(
                    "frame {idx} keyframe flag ({}) disagreed with Annex-B IDR NAL ({})",
                    encoded.is_keyframe, nal_info.has_idr
                );
                return ExitCode::FAILURE;
            }

            if encoded.is_keyframe {
                let Some(sps) = nal_info.sps else {
                    eprintln!("keyframe {idx} is missing an SPS NAL unit");
                    return ExitCode::FAILURE;
                };
                if !nal_info.has_pps {
                    eprintln!("keyframe {idx} is missing a PPS NAL unit");
                    return ExitCode::FAILURE;
                }
                if !sps.is_compatible_with_42e01f() {
                    eprintln!("keyframe {idx} SPS {sps:?} is incompatible with SDP profile-level-id=42e01f");
                    return ExitCode::FAILURE;
                }
                let mut fresh_decoder = match Decoder::new() {
                    Ok(d) => d,
                    Err(err) => {
                        eprintln!("OpenH264 fresh Decoder::new failed on keyframe {idx}: {err}");
                        return ExitCode::FAILURE;
                    }
                };
                match fresh_decoder.decode(&encoded.annex_b) {
                    Ok(Some(yuv)) if yuv.dimensions() == (encoded.width as usize, encoded.height as usize) => {
                        independent_keyframe_decodes += 1;
                    }
                    Ok(Some(yuv)) => {
                        eprintln!(
                            "fresh decode of keyframe {idx} returned dimensions {:?}, expected ({}, {})",
                            yuv.dimensions(),
                            encoded.width,
                            encoded.height
                        );
                        return ExitCode::FAILURE;
                    }
                    Ok(None) => {
                        eprintln!("fresh decode of keyframe {idx} returned no picture");
                        return ExitCode::FAILURE;
                    }
                    Err(err) => {
                        eprintln!("fresh decode of keyframe {idx} failed: {err}");
                        return ExitCode::FAILURE;
                    }
                }
                keyframe_indices.push(idx);
                sps_info = Some(sps);
            }

            let decoded = match decoder.decode(&encoded.annex_b) {
                Ok(Some(yuv)) => yuv,
                Ok(None) => {
                    eprintln!("OpenH264 decoder returned no picture for frame {idx}");
                    return ExitCode::FAILURE;
                }
                Err(err) => {
                    eprintln!("OpenH264 decode failed on frame {idx}: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let (dw, dh) = decoded.dimensions();
            if (dw as u32, dh as u32) != (encoded.width, encoded.height) {
                eprintln!(
                    "decoded frame {idx} dimensions {dw}x{dh} did not match encoded {}x{}",
                    encoded.width, encoded.height
                );
                return ExitCode::FAILURE;
            }
            decoded_dims = (dw as u32, dh as u32);
            frames_decoded += 1;

            let frame = Frame::from_yuv(&decoded);
            let Some(pattern) = Pattern::new(dw as u32, dh as u32) else {
                eprintln!("decoded frame {dw}x{dh} is smaller than the fiducial grid");
                return ExitCode::FAILURE;
            };
            let comparison = match compare_cells_tolerant(&frame, &pattern, H264_CELL_TOLERANCE) {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("fiducial cell comparison failed on frame {idx}: {err}");
                    return ExitCode::FAILURE;
                }
            };
            frames_compared += 1;
            let replace = worst_comparison.as_ref().is_none_or(|prev: &crate::capture::CellComparison| {
                comparison.mismatched > prev.mismatched
                    || (comparison.mismatched == prev.mismatched && comparison.max_delta > prev.max_delta)
            });
            if replace {
                worst_comparison = Some(comparison);
            }
            if idx + 1 < frame_count && args.pace_ms > 0 {
                std::thread::sleep(Duration::from_millis(args.pace_ms));
            }
        }

        capturer.stop();
        if !capturer.is_stopped() || capturer.capture_and_encode().is_ok() {
            eprintln!("capturer did not stop deterministically");
            return ExitCode::FAILURE;
        }
        let source_frames_received = capturer.source_frames_received();
        let source_frames_delta =
            source_frames_received.zip(initial_source_frames).map(|(after, before)| after.saturating_sub(before));
        let late_source_frames_delta = (sample_source_frames.len() >= 2).then(|| {
            let len = sample_source_frames.len();
            sample_source_frames[len - 1].saturating_sub(sample_source_frames[len - 2])
        });
        let intervals_with_source_progress = (!sample_source_frames.is_empty())
            .then(|| sample_source_frames.windows(2).filter(|pair| pair[1] > pair[0]).count());
        let teardown_verified = capturer.teardown_verified();
        let remaining_pipewire_streams = if let Some(observed) = observed_pipewire_graph.as_ref() {
            match wait_for_pipewire_nodes_gone(observed, Duration::from_secs(2)) {
                Ok(count) => Some(count),
                Err(err) => {
                    eprintln!("pw-dump teardown check failed: {err}");
                    return ExitCode::FAILURE;
                }
            }
        } else {
            None
        };
        if initial_backend == "wayland-pipewire" {
            if args.pace_ms > 0
                && frame_count >= 2
                && (late_source_frames_delta.unwrap_or(0) < 1 || intervals_with_source_progress.unwrap_or(0) < 1)
            {
                eprintln!(
                    "Wayland PipeWire source delivery did not advance during paced capture \
                     (delta={source_frames_delta:?}, late_delta={late_source_frames_delta:?}, \
                     intervals_with_progress={intervals_with_source_progress:?})"
                );
                return ExitCode::FAILURE;
            }
            if teardown_verified != Some(true) {
                eprintln!(
                    "Wayland portal Session::Close() teardown was not verified before process exit: {teardown_verified:?}"
                );
                return ExitCode::FAILURE;
            }
            if remaining_pipewire_streams != Some(0) {
                eprintln!("PipeWire capture stream remained active after stop(): {remaining_pipewire_streams:?}");
                return ExitCode::FAILURE;
            }
        }

        let Some(sps) = sps_info else {
            eprintln!("missing SPS NAL unit in H.264 stream");
            return ExitCode::FAILURE;
        };
        let Some(comparison) = worst_comparison else {
            eprintln!("no decoded frames were compared against the fiducial");
            return ExitCode::FAILURE;
        };

        let probe = CaptureProbe {
            backend: initial_backend,
            display,
            coordinate_space,
            encoded_width,
            encoded_height,
            decoded_width: decoded_dims.0,
            decoded_height: decoded_dims.1,
            frames_captured: frame_count,
            frames_decoded,
            frames_compared,
            keyframe_indices,
            independent_keyframe_decodes,
            sps_profile_idc: sps.profile_idc,
            sps_constraint_flags: sps.constraint_flags,
            sps_level_idc: sps.level_idc,
            cells_checked: comparison.checked,
            cells_mismatched: comparison.mismatched,
            max_channel_delta: comparison.max_delta,
            comparison_summary: comparison.to_string(),
            source_frames_received,
            source_frames_delta,
            late_source_frames_delta,
            intervals_with_source_progress,
            active_pipewire_graph_observed,
            teardown_verified,
            remaining_pipewire_streams,
        };
        if let Err(err) = serde_json::to_writer(io::stdout(), &probe) {
            eprintln!("cannot serialize capture probe: {err}");
            return ExitCode::FAILURE;
        }
        ExitCode::SUCCESS
    }

    #[derive(Debug, Clone)]
    struct ObservedPipeWireGraph {
        producer_node_id: u32,
        producer_serial: Option<String>,
        consumer_node_id: u32,
        consumer_serial: Option<String>,
        consumer_client_id: Option<u64>,
        consumer_client_serial: Option<String>,
        link_serial: Option<String>,
    }

    fn json_object_serial(obj: &serde_json::Value) -> Option<String> {
        let serial = &obj["info"]["props"]["object.serial"];
        serial
            .as_u64()
            .filter(|&v| v > 0)
            .map(|v| v.to_string())
            .or_else(|| serial.as_str().map(str::trim).filter(|s| !s.is_empty() && *s != "0").map(str::to_owned))
    }

    fn run_pw_dump_bounded(timeout: Duration) -> Result<Vec<serde_json::Value>> {
        let deadline = Instant::now() + timeout;
        let mut cmd = std::process::Command::new("pw-dump");
        cmd.arg("-N").stdout(Stdio::piped()).stderr(Stdio::piped());
        // SAFETY: `setpgid(0, 0)` is async-signal-safe and isolates `pw-dump` (plus any wrapper
        // descendants) in its own process group so a timeout kills the whole group cleanly.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().context("cannot execute pw-dump")?;
        let pgid = i32::try_from(child.id()).ok();

        let mut stdout = child.stdout.take().context("pw-dump stdout pipe missing")?;
        let mut stderr = child.stderr.take().context("pw-dump stderr pipe missing")?;
        let (out_tx, out_rx) = std::sync::mpsc::sync_channel(1);
        let (err_tx, err_rx) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf);
            let _ = out_tx.send(buf);
        });
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf);
            let _ = err_tx.send(buf);
        });

        let status = loop {
            if let Some(status) = child.try_wait().context("cannot poll pw-dump process")? {
                break status;
            }
            if Instant::now() >= deadline {
                if let Some(pgid) = pgid {
                    // SAFETY: `pgid` is the positive process-group ID we created for `child`.
                    unsafe {
                        libc::kill(-pgid, libc::SIGKILL);
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
                bail!("pw-dump timed out after {} ms", timeout.as_millis());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(remaining.min(Duration::from_millis(10)));
        };

        let kill_pgid = || {
            if let Some(pgid) = pgid {
                // SAFETY: `pgid` is the positive process-group ID we created for `child`.
                unsafe {
                    libc::kill(-pgid, libc::SIGKILL);
                }
            }
        };
        let stdout_budget = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(200));
        let stdout_bytes = out_rx.recv_timeout(stdout_budget).map_err(|_| {
            kill_pgid();
            anyhow::anyhow!("timed out draining pw-dump stdout after process exit")
        })?;
        let stderr_budget = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(200));
        let stderr_bytes = err_rx.recv_timeout(stderr_budget).map_err(|_| {
            kill_pgid();
            anyhow::anyhow!("timed out draining pw-dump stderr after process exit")
        })?;
        if !status.success() {
            bail!("pw-dump exited with status {} ({})", status, String::from_utf8_lossy(&stderr_bytes).trim());
        }
        let objects: serde_json::Value = serde_json::from_slice(&stdout_bytes).map_err(|err| {
            let preview = String::from_utf8_lossy(&stdout_bytes);
            let snippet: String = preview.chars().take(240).collect();
            anyhow::anyhow!("cannot parse pw-dump JSON output: {err} (stdout preview: {snippet:?})")
        })?;
        let Some(arr) = objects.as_array() else {
            bail!("pw-dump output was not a JSON array");
        };
        Ok(arr.clone())
    }

    fn wait_for_active_pipewire_graph(
        identity: &PipeWireStreamIdentity,
        timeout: Duration,
    ) -> Result<Option<ObservedPipeWireGraph>> {
        let Some(consumer_node_id) = identity.consumer_node_id else {
            bail!("wayland-pipewire backend did not report consumer stream node ID while active");
        };
        let self_pid = serde_json::json!(std::process::id());
        let deadline = Instant::now() + timeout;
        let mut last_summary = String::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                if !last_summary.is_empty() {
                    eprintln!("{last_summary}");
                }
                return Ok(None);
            }
            match run_pw_dump_bounded(remaining) {
                Ok(arr) => {
                    let own_clients: Vec<(u64, Option<String>)> = arr
                        .iter()
                        .filter(|obj| {
                            obj["type"] == "PipeWire:Interface:Client"
                                && obj["info"]["props"]["application.process.id"] == self_pid
                        })
                        .filter_map(|obj| obj["id"].as_u64().map(|id| (id, json_object_serial(obj))))
                        .collect();
                    let producer = arr.iter().find(|obj| {
                        obj["type"] == "PipeWire:Interface:Node"
                            && match identity.producer_serial.as_deref() {
                                Some(serial) => json_object_serial(obj).as_deref() == Some(serial),
                                None => obj["id"] == serde_json::json!(identity.producer_node_id),
                            }
                    });
                    let consumer = arr.iter().find(|obj| {
                        obj["type"] == "PipeWire:Interface:Node"
                            && obj["id"] == serde_json::json!(consumer_node_id)
                            && obj["info"]["props"]["client.id"].as_u64().is_some_and(|cid| {
                                own_clients.iter().any(|(id, serial)| *id == cid && serial.is_some())
                            })
                    });
                    let resolved_producer_id = producer
                        .and_then(|p| p["id"].as_u64())
                        .and_then(|id| u32::try_from(id).ok())
                        .unwrap_or(identity.producer_node_id);
                    let link = arr.iter().find(|obj| {
                        obj["type"] == "PipeWire:Interface:Link"
                            && obj["info"]["output-node-id"] == serde_json::json!(resolved_producer_id)
                            && obj["info"]["input-node-id"] == serde_json::json!(consumer_node_id)
                            && obj["info"]["state"] == "active"
                    });
                    if let (Some(prod), Some(cons), Some(lnk)) = (producer, consumer, link) {
                        let consumer_client_id = cons["info"]["props"]["client.id"].as_u64();
                        let consumer_client_serial = consumer_client_id.and_then(|cid| {
                            own_clients.iter().find(|(id, _)| *id == cid).and_then(|(_, serial)| serial.clone())
                        });
                        if consumer_client_serial.is_some() {
                            return Ok(Some(ObservedPipeWireGraph {
                                producer_node_id: resolved_producer_id,
                                producer_serial: json_object_serial(prod).or_else(|| identity.producer_serial.clone()),
                                consumer_node_id,
                                consumer_serial: json_object_serial(cons),
                                consumer_client_id,
                                consumer_client_serial,
                                link_serial: json_object_serial(lnk),
                            }));
                        }
                    }
                    last_summary = format!(
                        "active PipeWire graph incomplete for {identity:?}: \
                         own_clients={own_clients:?} producer_present={} consumer_present={} active_link_present={}",
                        producer.is_some(),
                        consumer.is_some(),
                        link.is_some()
                    );
                }
                Err(err) => {
                    if Instant::now() >= deadline {
                        return Err(err);
                    }
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(remaining.min(Duration::from_millis(50)));
        }
    }

    fn wait_for_pipewire_nodes_gone(observed: &ObservedPipeWireGraph, timeout: Duration) -> Result<usize> {
        let self_pid = serde_json::json!(std::process::id());
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("timed out waiting for PipeWire objects {observed:?} to disappear");
            }
            match run_pw_dump_bounded(remaining) {
                Ok(arr) => {
                    let leftovers: Vec<&serde_json::Value> = arr
                        .iter()
                        .filter(|obj| {
                            let is_producer = obj["type"] == "PipeWire:Interface:Node"
                                && match observed.producer_serial.as_deref() {
                                    Some(serial) => json_object_serial(obj).as_deref() == Some(serial),
                                    None => obj["id"] == serde_json::json!(observed.producer_node_id),
                                };
                            let is_consumer = obj["type"] == "PipeWire:Interface:Node"
                                && match observed.consumer_serial.as_deref() {
                                    Some(serial) => json_object_serial(obj).as_deref() == Some(serial),
                                    None => {
                                        obj["id"] == serde_json::json!(observed.consumer_node_id)
                                            && obj["info"]["props"]["application.process.id"] == self_pid
                                    }
                                };
                            let is_link = obj["type"] == "PipeWire:Interface:Link"
                                && match observed.link_serial.as_deref() {
                                    Some(serial) => json_object_serial(obj).as_deref() == Some(serial),
                                    None => {
                                        obj["info"]["output-node-id"] == serde_json::json!(observed.producer_node_id)
                                            && obj["info"]["input-node-id"]
                                                == serde_json::json!(observed.consumer_node_id)
                                    }
                                };
                            let is_consumer_client = obj["type"] == "PipeWire:Interface:Client"
                                && match observed.consumer_client_serial.as_deref() {
                                    Some(serial) => json_object_serial(obj).as_deref() == Some(serial),
                                    None => {
                                        observed
                                            .consumer_client_id
                                            .is_some_and(|cid| obj["id"] == serde_json::json!(cid))
                                            && obj["info"]["props"]["application.process.id"] == self_pid
                                    }
                                };
                            is_producer || is_consumer || is_link || is_consumer_client
                        })
                        .collect();
                    if leftovers.is_empty() || Instant::now() >= deadline {
                        if !leftovers.is_empty() {
                            eprintln!("remaining PipeWire objects for {observed:?}: {leftovers:?}");
                        }
                        return Ok(leftovers.len());
                    }
                }
                Err(err) => {
                    // `pw-dump` in PipeWire 1.0.x can occasionally emit malformed JSON when a node
                    // is destroyed mid-sync right after `stop()`; retry until the deadline so a
                    // clean post-teardown JSON snapshot must still be parsed.
                    if Instant::now() >= deadline {
                        return Err(err);
                    }
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(remaining.min(Duration::from_millis(50)));
        }
    }

    pub struct Context<'a> {
        pub lab_bin: &'a Path,
        pub app_bin: &'a Path,
        pub timeout: Duration,
        pub say: &'a dyn Fn(&str),
        pub gap: &'a dyn Fn(&str),
    }

    pub fn check_capture(
        supervisor: &mut Supervisor,
        context: &Context,
        saved_at: &Path,
        mut grab: impl FnMut(&mut Supervisor, Instant) -> Result<Frame>,
    ) -> Result<Comparison> {
        let pattern = Pattern::new(WIDTH, HEIGHT).expect("the lab size is larger than the grid");
        let deadline = supervisor::deadline(context.timeout)?;
        let mut mismatch = None;
        loop {
            supervisor::check_interrupt()?;
            supervisor.check_daemons()?;
            if Instant::now() >= deadline {
                if let Some(comparison) = mismatch {
                    bail!("the capture does not show the fiducial: {comparison} (saved at {})", saved_at.display());
                }
                bail!("timed out waiting for the fiducial");
            }
            let comparison = compare(&grab(supervisor, deadline)?, &pattern)?;
            if comparison.matches() {
                if Instant::now() >= deadline {
                    bail!("timed out comparing the fiducial");
                }
                return Ok(comparison);
            }
            mismatch = Some(comparison);
            pause(CAPTURE_RETRY.min(deadline.saturating_duration_since(Instant::now())))?;
        }
    }

    struct Output {
        file: fs::File,
        socket: bool,
    }

    impl Output {
        fn open(stream: impl AsFd) -> io::Result<Self> {
            let mut file = fs::File::from(stream.as_fd().try_clone_to_owned()?);
            let kind = file.metadata()?.file_type();
            if kind.is_fifo() || kind.is_char_device() {
                // A dup shares O_NONBLOCK with the caller. Reopen to keep the flag private.
                file = fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
                    .open(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
            }
            Ok(Self { file, socket: kind.is_socket() })
        }

        fn write(&self, line: &str) -> io::Result<usize> {
            if !self.socket {
                return (&self.file).write(line.as_bytes());
            }
            // SAFETY: the file and the entire byte slice stay live for the send.
            let n = unsafe {
                libc::send(
                    self.file.as_raw_fd(),
                    line.as_ptr().cast(),
                    line.len(),
                    libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                )
            };
            if n < 0 { Err(io::Error::last_os_error()) } else { Ok(n as usize) }
        }
    }

    pub fn main() -> ExitCode {
        let args = Args::parse();
        if args.session == Session::ProbeDisplays {
            return run_probe_displays();
        }
        if args.session == Session::ProbeCapture {
            return run_probe_capture(&args);
        }
        if args.session == Session::ProbeDiagnostics {
            return crate::input_verify::run_probe_diagnostics();
        }
        if args.session == Session::ProbeWindows {
            return crate::windows::run_probe_windows();
        }
        if args.session == Session::WindowFixture {
            return crate::windows::run_fixture(args.fixture_out.as_deref(), args.fixture_wm);
        }
        if args.session == Session::SwayWindowFixture {
            return crate::sway_windows::run_fixture(args.fixture_out.as_deref());
        }
        if args.session == Session::PickerX11Fixture {
            return crate::picker::run_x11_fixture(args.fixture_out.as_deref());
        }
        if args.session == Session::PickerSwayFixture {
            return crate::picker::run_sway_fixture(args.fixture_out.as_deref());
        }
        if args.session == Session::ProbeX11Grabs {
            return crate::picker::run_probe_x11_grabs();
        }
        if args.session == Session::ProbeOverlay {
            return gnome::run_probe_overlay();
        }
        if args.session == Session::ProbeScreenTools {
            return crate::screen_tools::run_probe(args.fixture_out.as_deref());
        }
        if args.session == Session::LiveMaskGuard {
            return crate::e2e::privacy_live::run_live_mask_guard();
        }
        if args.session == Session::ProbeInput {
            let Some(socket) = args.control_socket.as_deref() else {
                eprintln!("probe-input requires --control-socket");
                return ExitCode::FAILURE;
            };
            let forced = match args.force_backend.as_deref() {
                Some(raw) => match crate::input_verify::parse_force_backend(raw) {
                    Ok(backend) => Some(backend),
                    Err(err) => {
                        eprintln!("{err:#}");
                        return ExitCode::FAILURE;
                    }
                },
                None => None,
            };
            return crate::input_verify::run_probe_input(socket, args.dry_run, forced);
        }
        if let Err(error) = supervisor::take_over_signals_and_orphans() {
            let _ = writeln!(std::io::stderr(), "FAIL {}: {error:#}", args.session.name());
            return ExitCode::FAILURE;
        }
        let output = Output::open(io::stdout()).or_else(|_| Output::open(io::stderr())).ok();
        let session = args.session.name();
        let report = |line: &str| {
            if let Some(output) = &output {
                let _ = output.write(&format!("{line}\n"));
            }
        };
        let say = |line: &str| report(&format!("{session}: {line}"));
        let gap = |line: &str| report(&format!("GAP {session}: {line}"));
        let work = match WorkDir::create(session) {
            Ok(work) => work,
            Err(error) => {
                report(&format!("FAIL {session}: {error:#}"));
                return ExitCode::FAILURE;
            }
        };
        say(&format!("work directory {}", work.root.display()));

        let started = Instant::now();
        let mut supervisor = None;
        let outcome = prepare(&args, &work).and_then(|(lab_bin, app_bin, env)| {
            let supervisor = supervisor.insert(Supervisor::new(&work.root, env)?);
            let context = Context {
                lab_bin: &lab_bin,
                app_bin: &app_bin,
                timeout: Duration::from_secs(args.timeout),
                say: &say,
                gap: &gap,
            };
            if matches!(args.session, Session::X11 | Session::Wayland) {
                let display = if args.session == Session::X11 {
                    opendyv_platform::DisplayServer::X11
                } else {
                    opendyv_platform::DisplayServer::Wayland
                };
                let mut saved = None;
                for phase in ["author", "import"] {
                    let desktop = WorkDir::create(phase)?;
                    let mut lab =
                        Supervisor::new(&desktop.root, desktop.env(supervisor.env("PATH").unwrap().to_owned()))?;
                    say(&format!("procedure {phase} desktop {}", desktop.root.display()));
                    let result = crate::e2e::procedure::exercise(&mut lab, &context, display, &mut saved);
                    let stopped = lab.shutdown();
                    if !stopped.left.is_empty() {
                        bail!("procedure {phase} desktop cleanup failed: {stopped}");
                    }
                    result.with_context(|| format!("procedure {phase} desktop {}", desktop.root.display()))?;
                    fs::remove_dir_all(&desktop.root)?;
                }
            }
            match args.session {
                Session::X11 => x11::run(supervisor, &context),
                Session::Wayland => wayland::run(supervisor, &context),
                Session::Gnome => gnome::run(supervisor, &context),
                Session::Ghost => crate::e2e::ghost::run(supervisor, &context),
                Session::Fork => crate::e2e::fork::run(supervisor, &context),
                Session::ProbeDisplays
                | Session::ProbeCapture
                | Session::ProbeInput
                | Session::ProbeDiagnostics
                | Session::ProbeWindows
                | Session::WindowFixture
                | Session::SwayWindowFixture
                | Session::PickerX11Fixture
                | Session::PickerSwayFixture
                | Session::ProbeX11Grabs
                | Session::ProbeOverlay
                | Session::ProbeScreenTools
                | Session::LiveMaskGuard => unreachable!("handled before supervisor setup"),
            }
        });
        let cleanup = supervisor.as_mut().map(Supervisor::shutdown).unwrap_or_default();
        say(&format!("cleanup: {cleanup}"));

        let seconds = started.elapsed().as_secs_f64();
        let root = work.root.clone();
        drop(work);
        if args.keep {
            say(&format!("kept {}", root.display()));
        }
        let result = outcome.and_then(|()| {
            if !cleanup.left.is_empty() {
                bail!("processes outlived the session");
            }
            Ok(())
        });
        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            let interrupt = supervisor::check_interrupt().err();
            let (status, line) = match interrupt.as_ref().or(result.as_ref().err()) {
                None => (ExitCode::SUCCESS, format!("PASS {session} in {seconds:.1} s\n")),
                Some(error) => match error.downcast_ref::<Interrupted>() {
                    Some(Interrupted(signal)) => (
                        ExitCode::from(128u8.saturating_add(*signal as u8)),
                        format!("INTERRUPTED {session}: {error}; logs in {}\n", root.display()),
                    ),
                    None => (
                        ExitCode::FAILURE,
                        format!("FAIL {session}: {error:#}\nFAIL {session}: logs in {}\n", root.display()),
                    ),
                },
            };
            if let Some(output) = &output
                && let Err(error) = output.write(&line)
                && matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted)
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            if status == ExitCode::SUCCESS
                && !args.keep
                && let Err(error) = fs::remove_dir_all(&root)
            {
                say(&format!("cannot remove {}: {error}", root.display()));
            }
            return status;
        }
    }

    fn prepare(args: &Args, work: &WorkDir) -> Result<(PathBuf, PathBuf, BTreeMap<OsString, OsString>)> {
        let path = std::env::var_os("PATH").unwrap_or_else(|| DEFAULT_PATH.into());
        let missing: Vec<&str> =
            args.session.tools().iter().copied().filter(|tool| find_in_path(&path, tool).is_none()).collect();
        if !missing.is_empty() {
            let deps = if args.session == Session::Gnome { "lab/install-deps.sh gnome" } else { "lab/install-deps.sh" };
            bail!("missing tools: {}; install them with {deps}", missing.join(", "));
        }
        let lab_bin = match &args.lab_bin {
            Some(path) => path.clone(),
            None => std::env::current_exe().context("cannot locate this program")?.with_file_name("opendyv-lab"),
        };
        if !lab_bin.is_file() {
            bail!("{} does not exist; build it with cargo build -p opendyv-lab --bins", lab_bin.display());
        }
        let app_bin = match &args.app_bin {
            Some(path) => path.clone(),
            None => std::env::current_exe().context("cannot locate this program")?.with_file_name("opendyv"),
        };
        if !app_bin.is_file() {
            bail!("{} does not exist; build it with cargo build -p opendyv-app --bin opendyv", app_bin.display());
        }
        Ok((lab_bin.canonicalize()?, app_bin.canonicalize()?, work.env(path)))
    }

    fn find_in_path(path: &std::ffi::OsStr, tool: &str) -> Option<PathBuf> {
        std::env::split_paths(path).map(|dir| dir.join(tool)).find(|candidate| candidate.is_file())
    }

    struct WorkDir {
        root: PathBuf,
        runtime: PathBuf,
    }

    impl Drop for WorkDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.runtime);
        }
    }

    impl WorkDir {
        fn create(session: &str) -> Result<Self> {
            let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
            let root = std::env::temp_dir().join(format!("opendyv-lab-smoke-{session}-{stamp}-{}", std::process::id()));
            let mut builder = DirBuilder::new();
            builder.mode(0o700);
            builder.create(&root).with_context(|| format!("cannot create {}", root.display()))?;
            for dir in ["home", "home/.config", "home/.cache", "home/.local/share", "home/.local/state", "tmp"] {
                builder.recursive(true).create(root.join(dir))?;
            }
            let runtime = PathBuf::from(format!("/tmp/odv-{session}-{stamp}-{}", std::process::id()));
            builder.recursive(false).create(&runtime).context("cannot create the private runtime directory")?;
            Ok(Self { root, runtime })
        }

        fn env(&self, path: OsString) -> BTreeMap<OsString, OsString> {
            let home = self.root.join("home");
            let runtime = &self.runtime;
            let mut env = BTreeMap::new();
            let mut set = |key: &str, value: OsString| env.insert(OsString::from(key), value);
            set("PATH", path);
            set("LANG", "C.UTF-8".into());
            set("HOME", home.clone().into());
            set("XDG_CONFIG_HOME", home.join(".config").into());
            set("XDG_CACHE_HOME", home.join(".cache").into());
            set("XDG_DATA_HOME", home.join(".local/share").into());
            set("XDG_STATE_HOME", home.join(".local/state").into());
            set("XDG_RUNTIME_DIR", runtime.clone().into());
            set("TMPDIR", self.root.join("tmp").into());
            set("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}", runtime.join("bus").display()).into());
            set("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}", runtime.join("no-system-bus").display()).into());
            // Pin YDOTOOL_SOCKET to an unused private path so native runs can never fall back to
            // a host `/tmp/.ydotool_socket` daemon.
            set("YDOTOOL_SOCKET", runtime.join("no-ydotool-socket").into());
            set("OPENDYV_NO_UPDATE_CHECK", "1".into());
            env
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_full_pipe_returns_would_block_without_changing_the_callers_flags() {
            let (_reader, writer) = io::pipe().unwrap();
            let output = Output::open(&writer).unwrap();
            let flags = |file: &dyn AsFd| {
                let flags = unsafe { libc::fcntl(file.as_fd().as_raw_fd(), libc::F_GETFL) };
                assert!(flags >= 0);
                flags & libc::O_NONBLOCK
            };
            assert_eq!(flags(&writer), 0);
            assert_ne!(flags(&output.file), 0);
            let page = "x".repeat(4096);
            while output.write(&page).is_ok() {}
            assert_eq!(output.write("PASS\n").unwrap_err().kind(), io::ErrorKind::WouldBlock);
        }

        #[test]
        fn children_get_a_private_session_and_none_of_the_callers() {
            let work = WorkDir::create("test").unwrap();
            let env = work.env("/bin".into());
            for leaked in ["DISPLAY", "WAYLAND_DISPLAY", "SWAYSOCK", "XAUTHORITY", "LIBEI_SOCKET"] {
                assert!(!env.contains_key(&OsString::from(leaked)), "{leaked} must not be set");
            }
            assert_eq!(env[&OsString::from("XDG_RUNTIME_DIR")], work.runtime);
            assert_eq!(env[&OsString::from("YDOTOOL_SOCKET")], work.runtime.join("no-ydotool-socket"));
            for (key, name) in [("DBUS_SESSION_BUS_ADDRESS", "bus"), ("DBUS_SYSTEM_BUS_ADDRESS", "no-system-bus")] {
                assert_eq!(
                    env[&OsString::from(key)],
                    OsString::from(format!("unix:path={}", work.runtime.join(name).display()))
                );
            }
            assert_eq!(env[&OsString::from("HOME")], work.root.join("home"));
            assert_eq!(env[&OsString::from("OPENDYV_NO_UPDATE_CHECK")], "1");
            fs::remove_dir_all(&work.root).unwrap();
        }
    }
}
