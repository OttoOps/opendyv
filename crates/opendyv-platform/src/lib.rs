pub mod audio;
pub mod capture;
pub mod desktop;
pub mod display;
#[cfg(target_os = "windows")]
mod gdi;
pub mod ghost;
pub mod input;
pub mod lens;
mod linux_evdev;
pub mod linux_probe;
pub mod overlay;
#[cfg(target_os = "linux")]
mod perfuncted;
pub mod privacy;
#[cfg(target_os = "linux")]
mod wayland_portal;
pub mod window_picker;
pub mod window_tracking;
#[cfg(any(target_os = "linux", test))]
mod ydotool;

use serde::{Deserialize, Serialize};

pub use audio::{
    AudioCaptureConfig, AudioCaptureDiagnostics, AudioCapturePipeline, AudioCaptureStream, AudioDeviceSummary,
    AudioFrameDiagnostics, AudioPlaybackBuffer, AudioPlaybackConfig, AudioPlaybackSink, AudioPlaybackSinkSnapshot,
    AudioPlaybackSinkState, AudioPlaybackSnapshot, AudioStreamFormat, EncodedAudioFrame, MAX_CAPTURE_CHANNEL_CAPACITY,
    OPUS_CHANNELS, OPUS_FRAME_DURATION, OPUS_FRAME_DURATION_MS, OPUS_FRAME_INTERLEAVED_SAMPLES,
    OPUS_FRAME_SAMPLES_PER_CHANNEL, OPUS_MAX_PACKET_BYTES, OPUS_SAMPLE_RATE, OpusAudioDecoder, OpusAudioEncoder,
    StereoResampler, probe_audio_devices,
};
pub use capture::{
    AnnexBFrameInfo, CaptureGeometry, CaptureSource, CaptureTarget, DisplayStill, EncodedVideoFrame,
    H264ScreenCapturer, H264SpsInfo, capture_still, inspect_annex_b_frame, parse_annex_b_sps,
};
pub use desktop::{DesktopAccess, DesktopHook, DesktopState, SessionDesktop};
pub use display::{
    DisplayCoordinateSpace, DisplayDiscovery, DisplayInfo, PictureSize, list_displays, list_displays_detailed,
    primary_display, same_session_display,
};
pub use ghost::{
    GhostDesktop, GhostFrame, GhostHomeChange, GhostHomeChangeKind, GhostHomeReview, GhostInput, GhostPreview,
    GhostTarget, GhostUserInput, WriterPause,
};
pub use input::{
    BlockDetail, BlockReason, ConfirmationRequest, DesktopCommandExecutor, ExecutorConfig, FOCUS_SETTLE, InputApproval,
    InputBackendKind, InputOutcome, InputPrivacy, detect_input_backend,
};
pub use lens::{
    Lens, LensError, LensPause, LensScope, LensSlot, LensSource, LensStep, LensTarget, LensTransform,
    LensTransitionGuard,
};
pub use linux_probe::{
    GhostReadiness, LinuxAudioProbe, LinuxCapabilities, LinuxPerfunctedProbe, LinuxPipeWireProbe, LinuxPortalProbe,
    LinuxSessionProbe, LinuxUinputProbe, LinuxX11Probe, LinuxYdotoolProbe, PlatformReadiness, PortalRemoteDesktopProbe,
    PortalScreenCastProbe, ReadinessCheck, ReadinessStatus, evaluate_platform_readiness, portal_window_lens_available,
    probe_ghost_readiness, probe_portal_window_lens,
};
pub use overlay::{
    AnnotationCapability, DesktopOverlay, MIN_SCREEN_DRAG, OverlayDrawable, OverlayError, OverlayLink, OverlayNotice,
    OverlayOutcome, OverlayState, SELECT_TIMEOUT, SELECTING_LABEL, ScreenSelector, Selection, ZoneBorder,
    probe_desktop_annotations, probe_screen_mask_tools, screen_selection,
};
pub use privacy::{
    ActiveReveal, AppDecision, AppMatch, AppPolicyMode, AppRule, AutoShieldConfig, CurtainHook, DenyMatch, DesktopRect,
    EncodedMask, ExclusionRect, FrameMask, GUARD_LINGER, Hotkey, InputGate, InputGateConfig, LensAppField,
    MaskGeometry, MaskPlan, MaskSource, MaskStyle, Masker, MissingSource, NormalizedRect, Outline, PendingWindow,
    PixelRect, PolicyEdit, PolicyError, PolicyLock, PolicyOrigin, PolicyRefusal, PrivacyHealth, PrivacyMaskProvider,
    PrivacyPolicy, PrivacyPolicyHandle, PrivacyPolicyState, PrivacyProfile, ProfileLens, ProfileLensKind, RegionKind,
    RegionMask, Reveal, RevealFor, RevealTarget, RuleMode, RuleScope, ScreenGuard, ScreenGuards, SensitiveAppPreset,
    Shield, SourceFault, Unavailable, WindowIdentity, WindowScope, paint_region_preview, staleness_limit,
};
pub use window_picker::{
    FallbackAppEntry, FallbackAppSource, PickError, PickOptions, PickOutcome, PickedWindow, PickerCancellation,
    PickerFallback, PortalWindowLensFallback, collect_picker_fallback, discover_fallback_apps,
    discover_fallback_apps_from, discover_installed_desktop_apps, pick_window, pick_window_on_ghost,
    resolve_sway_overlay_click, resolve_window_at_point,
};
#[cfg(target_os = "macos")]
pub use window_tracking::CoreGraphicsWindowTracker;
#[cfg(target_os = "windows")]
pub use window_tracking::Win32WindowTracker;
pub use window_tracking::{
    BracketError, CaptureSpan, FrameExtents, KnownWindows, ProtectedRect, ProtectedSet, Protection, ProtectionReason,
    ResolveContext, ShownWorkspace, SnapshotError, WindowId, WindowInfo, WindowQuery, WindowRect, WindowSnapshot,
    WindowSnapshotPublisher, WindowSource, WindowSourceUnavailable, WindowTracker, WindowTrackingCapability,
    WindowTrackingProbe, WindowType, is_auth_prompt_window, is_notification_window, is_own_process,
    probe_window_tracking, session_window_tracker, snapshot_window_tracking,
};
#[cfg(target_os = "linux")]
pub use window_tracking::{SwayWindowTracker, X11WindowTracker};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayServer {
    Wayland,
    X11,
    Windows,
    MacOS,
    Headless,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlatformDiagnostics {
    pub os: String,
    pub arch: String,
    pub display_server: DisplayServer,
    pub display_coordinate_space: DisplayCoordinateSpace,
    pub input_backend: InputBackendKind,
    pub displays: Vec<DisplayInfo>,
    pub audio_devices: Vec<AudioDeviceSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linux: Option<LinuxCapabilities>,
    pub readiness: PlatformReadiness,
    pub desktop_annotations: AnnotationCapability,
    pub notes: Vec<String>,
}

/// Auto-detects the active OS & display server (Linux Wayland vs X11, Windows, macOS).
pub fn detect_display_server() -> DisplayServer {
    #[cfg(target_os = "macos")]
    {
        DisplayServer::MacOS
    }
    #[cfg(target_os = "windows")]
    {
        DisplayServer::Windows
    }
    #[cfg(target_os = "linux")]
    {
        let session_type = std::env::var("XDG_SESSION_TYPE").unwrap_or_default().to_lowercase();
        let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
            || std::env::var_os("WAYLAND_SOCKET").is_some_and(|v| !v.is_empty())
            || display::has_inherited_wayland_connection();
        let has_x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        if session_type == "wayland" || has_wayland {
            DisplayServer::Wayland
        } else if session_type == "x11" || has_x11 {
            DisplayServer::X11
        } else {
            DisplayServer::Headless
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        DisplayServer::Headless
    }
}

fn diagnostics_notes(
    display_server: DisplayServer,
    input_backend: InputBackendKind,
    portal_activatable_idle: bool,
) -> Vec<String> {
    let mut notes = Vec::new();

    match display_server {
        DisplayServer::Wayland => {
            notes.push(
                "Wayland detected: screen capture uses XDG Desktop Portal ScreenCast + PipeWire \
                 (may prompt once for screen-sharing consent)."
                    .into(),
            );
            match input_backend {
                InputBackendKind::LinuxWaylandPortal => {
                    notes.push(
                        "Input injection uses XDG Desktop Portal RemoteDesktop + EIS (libei) for unprivileged Wayland control."
                            .into(),
                    );
                }
                InputBackendKind::LinuxYdotool if portal_activatable_idle => {
                    notes.push(
                        "Input injection fallback `ydotool` detected, while XDG Desktop Portal is D-Bus-activatable and idle (live sessions may activate and prefer RemoteDesktop + EIS; see readiness for layout usability)."
                            .into(),
                    );
                }
                InputBackendKind::LinuxYdotool => {
                    notes.push(
                        "Input injection uses `ydotool` fallback via a reachable `ydotoold` socket (requires /dev/uinput access)."
                            .into(),
                    );
                }
                InputBackendKind::Unavailable if portal_activatable_idle => {
                    notes.push(
                        "XDG Desktop Portal is D-Bus-activatable but idle: RemoteDesktop (EIS) availability is pending activation (run `systemctl --user start xdg-desktop-portal` to verify live portal input, or start `ydotoold`)."
                            .into(),
                    );
                }
                InputBackendKind::Unavailable => {
                    notes.push(
                        "No Wayland input backend available: enable XDG Desktop Portal RemoteDesktop (EIS), start `ydotoold` with `ydotool`, or set OPENDYV_INPUT_BACKEND=perfuncted on wlroots."
                            .into(),
                    );
                }
                InputBackendKind::Enigo => {
                    notes.push(
                        "Input injection forced to enigo (XTest); native Wayland windows may ignore XWayland input."
                            .into(),
                    );
                }
                InputBackendKind::LinuxGhost | InputBackendKind::LinuxPerfuncted | InputBackendKind::DryRun => {}
            }
        }
        DisplayServer::X11 => {
            notes.push("X11 detected: screen capture uses X11 XShm/GetImage (x11rb).".into());
            if input_backend != InputBackendKind::LinuxPerfuncted {
                notes.push("Input uses XTest (enigo).".into());
            }
        }
        DisplayServer::Windows => {
            notes.push("Windows detected: screen capture uses GDI (xcap); input uses Win32 SendInput (enigo).".into());
        }
        DisplayServer::MacOS => {
            notes.push("macOS detected: grant Screen Recording and Accessibility permissions in System Settings for live capture/control.".into());
        }
        DisplayServer::Headless => {
            notes.push("No active graphical session detected ($WAYLAND_DISPLAY / $DISPLAY unset).".into());
        }
    }

    if input_backend == InputBackendKind::LinuxPerfuncted {
        notes.push("Perfuncted input selected via OPENDYV_INPUT_BACKEND. X11 requires pf 2.3.0 or later in the 2.x series. Wayland requires pf 2.3.1 or later in the 2.x series, native wlroots virtual input, and one unscaled output.".into());
    }

    notes
}

pub fn collect_diagnostics() -> PlatformDiagnostics {
    let display_server = detect_display_server();
    #[cfg(target_os = "linux")]
    let (linux, input_backend, audio_devices) = {
        let passive_audio = audio::probe_audio_devices_passive();
        let audio_probe = LinuxAudioProbe {
            accessible_input_nodes: passive_audio.accessible_input_nodes,
            accessible_output_nodes: passive_audio.accessible_output_nodes,
        };
        let caps = linux_probe::probe_linux_capabilities(display_server, audio_probe);
        let backend = input::select_input_backend(
            display_server,
            caps.perfuncted.selected,
            caps.portal.is_eis_ready(),
            caps.ydotool.cli_compatible == Some(true),
            caps.ydotool.socket_reachable,
        );
        (Some(caps), backend, passive_audio.devices)
    };
    #[cfg(not(target_os = "linux"))]
    let (linux, input_backend, audio_devices) =
        (None, input::detect_input_backend(display_server), probe_audio_devices());

    let discovery = list_displays_detailed()
        .unwrap_or_else(|_| DisplayDiscovery::empty(DisplayCoordinateSpace::for_display_server(display_server)));
    let readiness =
        evaluate_platform_readiness(display_server, input_backend, &discovery, &audio_devices, linux.as_ref());
    let desktop_annotations = probe_desktop_annotations(discovery.primary_display().ok().as_ref());
    let portal_activatable_idle =
        linux.as_ref().is_some_and(|l| l.portal.is_activatable_idle() && !l.portal.libei_socket_reachable);
    let notes = diagnostics_notes(display_server, input_backend, portal_activatable_idle);

    PlatformDiagnostics {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        display_server,
        display_coordinate_space: discovery.coordinate_space,
        input_backend,
        displays: discovery.displays,
        audio_devices,
        linux,
        readiness,
        desktop_annotations,
        notes,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    #[error("ghost desktop: {0}")]
    Ghost(String),
    #[error("screen capture error: {0}")]
    Capture(String),
    #[error("H.264 encoding error: {0}")]
    Encode(String),
    #[error("input execution error: {0}")]
    Input(String),
    #[error("{0}")]
    Blocked(input::BlockReason),
    #[error("{}", input::BlockReason::ConfirmationUnavailable)]
    ConfirmationRequired(Box<input::ConfirmationRequest>),
    #[error(transparent)]
    Overlay(#[from] OverlayError),
    #[error("audio device error: {0}")]
    Audio(String),
    #[error("audio unavailable: {0}")]
    AudioUnavailable(String),
    #[error("session desktop paused: active desktop changed")]
    DesktopPaused,
    #[error("no display found")]
    NoDisplay,
}

impl PlatformError {
    /// Whether the privacy gate stopped the command, which releases held input.
    pub(crate) fn is_privacy_stop(&self) -> bool {
        matches!(self, Self::Blocked(_) | Self::ConfirmationRequired(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x11_diagnostics_notes_reflect_enigo_xtest_without_xdotool() {
        let notes = diagnostics_notes(DisplayServer::X11, InputBackendKind::Enigo, false);
        assert!(notes.iter().any(|n| n.contains("XTest (enigo)")));
        assert!(!notes.iter().any(|n| n.contains("xdotool")));
    }

    #[test]
    fn wayland_diagnostics_notes_reflect_portal_pipewire_capture() {
        let notes = diagnostics_notes(DisplayServer::Wayland, InputBackendKind::LinuxYdotool, false);
        assert!(notes.iter().any(|n| n.contains("XDG Desktop Portal ScreenCast + PipeWire")));
    }

    #[test]
    fn wayland_diagnostics_notes_reflect_portal_ydotool_and_unavailable() {
        let portal_notes = diagnostics_notes(DisplayServer::Wayland, InputBackendKind::LinuxWaylandPortal, false);
        assert!(portal_notes.iter().any(|n| n.contains("RemoteDesktop") && n.contains("EIS")));

        let ydotool_notes = diagnostics_notes(DisplayServer::Wayland, InputBackendKind::LinuxYdotool, false);
        assert!(ydotool_notes.iter().any(|n| n.contains("ydotool") && n.contains("ydotoold")));

        let unavail_notes = diagnostics_notes(DisplayServer::Wayland, InputBackendKind::Unavailable, false);
        assert!(unavail_notes.iter().any(|n| n.contains("No Wayland input backend available")));
        assert!(unavail_notes.iter().any(|n| n.contains("RemoteDesktop")));
        assert!(unavail_notes.iter().any(|n| n.contains("ydotoold")));

        let pending_notes = diagnostics_notes(DisplayServer::Wayland, InputBackendKind::Unavailable, true);
        assert!(pending_notes.iter().any(|n| n.contains("pending activation")));
        assert!(!pending_notes.iter().any(|n| n.contains("No Wayland input backend available")));

        let pf_notes = diagnostics_notes(DisplayServer::Wayland, InputBackendKind::LinuxPerfuncted, false);
        assert!(pf_notes.iter().any(|n| n.contains("Perfuncted input selected")));
    }
}
