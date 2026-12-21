//! Non-mutating Linux runtime capability probes and cross-platform readiness evaluation for `opendyv doctor`.
//!
//! Probes inspect session environment variables, XDG Desktop Portal D-Bus interfaces (`ScreenCast`,
//! `RemoteDesktop`), PipeWire socket metadata/permissions, X11 extensions (`XTEST`, `MIT-SHM`),
//! `ydotoold` sockets, and `/dev/uinput` permissions using short bounded timeouts and read-only
//! checks. No probe opens a desktop consent dialog, activates a D-Bus or systemd socket-activated
//! daemon, injects input, or opens `/dev/uinput`.

#[cfg(any(target_os = "linux", test))]
use std::ffi::OsStr;
#[cfg(any(target_os = "linux", test))]
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::DisplayServer;
use crate::audio::AudioDeviceSummary;
use crate::display::{DisplayCoordinateSpace, DisplayDiscovery};
use crate::input::InputBackendKind;

#[cfg(any(target_os = "linux", test))]
const SOURCE_TYPE_MONITOR: u32 = 1;
#[cfg(any(target_os = "linux", test))]
const SOURCE_TYPE_WINDOW: u32 = 2;
#[cfg(any(target_os = "linux", test))]
const DEVICE_TYPE_KEYBOARD: u32 = 1;
#[cfg(any(target_os = "linux", test))]
const DEVICE_TYPE_POINTER: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadinessStatus {
    Ready,
    Degraded,
    Unavailable,
}

impl ReadinessStatus {
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Ready => "READY",
            Self::Degraded => "DEGRADED",
            Self::Unavailable => "UNAVAILABLE",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadinessCheck {
    pub status: ReadinessStatus,
    pub summary: String,
    pub remediation: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformReadiness {
    pub capture: ReadinessCheck,
    pub input: ReadinessCheck,
    pub audio: ReadinessCheck,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhostReadiness {
    pub check: ReadinessCheck,
    pub systemd_run: bool,
    pub cow_home: ReadinessCheck,
}

pub fn probe_ghost_readiness() -> GhostReadiness {
    #[cfg(target_os = "linux")]
    {
        let (check, systemd_run) = ghost_tools();
        GhostReadiness { check, systemd_run, cow_home: crate::ghost::home::probe() }
    }
    #[cfg(not(target_os = "linux"))]
    GhostReadiness {
        check: ReadinessCheck {
            status: ReadinessStatus::Unavailable,
            summary: "Ghost desktops require Linux".into(),
            remediation: Vec::new(),
        },
        systemd_run: false,
        cow_home: ReadinessCheck {
            status: ReadinessStatus::Unavailable,
            summary: "Copy-on-write ghost homes require Linux".into(),
            remediation: vec![],
        },
    }
}

pub(crate) fn ghost_tools() -> (ReadinessCheck, bool) {
    #[cfg(target_os = "linux")]
    return ghost_prerequisites(|tool| crate::ydotool::find_executable_on_path(tool).is_some());
    #[cfg(not(target_os = "linux"))]
    (probe_ghost_readiness().check, false)
}

#[cfg(any(target_os = "linux", test))]
fn ghost_prerequisites(found: impl Fn(&str) -> bool) -> (ReadinessCheck, bool) {
    let missing = ["sway", "dbus-daemon"].into_iter().filter(|tool| !found(tool)).collect::<Vec<_>>();
    let check = if missing.is_empty() {
        ReadinessCheck {
            status: ReadinessStatus::Ready,
            summary: "Found sway and dbus-daemon".into(),
            remediation: vec![],
        }
    } else {
        let tools = missing.join(", ");
        ReadinessCheck {
            status: ReadinessStatus::Unavailable,
            summary: format!("Missing {tools}"),
            remediation: vec![format!("Install {tools} on PATH")],
        }
    };
    (check, found("systemd-run"))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinuxSessionProbe {
    pub xdg_session_type: Option<String>,
    pub wayland_display_set: bool,
    pub wayland_socket_inherited: bool,
    pub wayland_named_socket_present: bool,
    pub x11_display_set: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortalScreenCastProbe {
    pub present: bool,
    pub version: Option<u32>,
    pub supports_monitor_source: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_window_source: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortalRemoteDesktopProbe {
    pub present: bool,
    pub version: Option<u32>,
    pub supports_eis: bool,
    pub supports_pointer_and_keyboard: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinuxPortalProbe {
    pub session_bus_available: bool,
    pub portal_service_running: bool,
    pub portal_service_activatable: bool,
    pub screencast: PortalScreenCastProbe,
    pub remote_desktop: PortalRemoteDesktopProbe,
    pub libei_socket_reachable: bool,
}

impl LinuxPortalProbe {
    /// Returns `true` when unprivileged Wayland EIS input is immediately usable via `$LIBEI_SOCKET`
    /// or a running XDG Desktop Portal `RemoteDesktop` v2+ service exposing pointer and keyboard.
    pub fn is_eis_ready(&self) -> bool {
        self.libei_socket_reachable
            || (self.remote_desktop.present
                && self.remote_desktop.supports_eis
                && self.remote_desktop.supports_pointer_and_keyboard == Some(true))
    }

    /// Returns `true` when `org.freedesktop.portal.Desktop` is D-Bus-activatable on the session bus
    /// but not currently running, so live sessions may activate it even though doctor did not.
    pub fn is_activatable_idle(&self) -> bool {
        self.session_bus_available && !self.portal_service_running && self.portal_service_activatable
    }
}

/// Non-mutating inspection of PipeWire's public Unix socket (`stat` + `faccessat` only; never
/// connects, so systemd `pipewire.socket` activation is never triggered).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinuxPipeWireProbe {
    pub socket_present: bool,
    pub socket_accessible: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinuxX11Probe {
    pub display_set: bool,
    pub server_reachable: bool,
    pub xtest_available: bool,
    pub mit_shm_available: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinuxUinputProbe {
    pub exists: bool,
    pub readable: bool,
    pub writable: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinuxYdotoolProbe {
    pub binary_found: bool,
    pub socket_present: bool,
    pub socket_reachable: bool,
    pub cli_compatible: Option<bool>,
    pub uinput: LinuxUinputProbe,
}

impl LinuxYdotoolProbe {
    pub fn is_ready(&self) -> bool {
        self.binary_found && self.socket_reachable && self.cli_compatible == Some(true)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinuxPerfunctedProbe {
    pub selected: bool,
    pub binary_found: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinuxAudioProbe {
    pub accessible_input_nodes: usize,
    pub accessible_output_nodes: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinuxCapabilities {
    pub session: LinuxSessionProbe,
    pub portal: LinuxPortalProbe,
    pub pipewire: LinuxPipeWireProbe,
    pub x11: LinuxX11Probe,
    pub ydotool: LinuxYdotoolProbe,
    pub perfuncted: LinuxPerfunctedProbe,
    #[serde(default)]
    pub audio: LinuxAudioProbe,
}

/// Sanitizes `$XDG_SESSION_TYPE` for diagnostic output, keeping only lowercase ASCII identifier
/// characters (`a-z`, `0-9`, `-`, `_`, `.`) up to 32 bytes so control characters never reach logs or JSON.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn sanitize_session_type(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let clean: String = trimmed
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .map(|c| c.to_ascii_lowercase())
        .take(32)
        .collect();
    (!clean.is_empty()).then_some(clean)
}

/// Whether `--app-lens portal` has a verified Wayland ScreenCast portal that advertises
/// `SOURCE_TYPE_WINDOW`, matching `capture::wayland_pipewire::select_source_types`.
///
/// An idle D-Bus-activatable portal returns `false` because passive probes do not activate D-Bus
/// services and therefore cannot verify `AvailableSourceTypes`.
pub fn portal_window_lens_available(display_server: DisplayServer, portal: &LinuxPortalProbe) -> bool {
    display_server == DisplayServer::Wayland
        && portal.session_bus_available
        && portal.portal_service_running
        && portal.screencast.present
        && portal.screencast.supports_window_source == Some(true)
}

/// Passively checks whether `--app-lens portal` has a usable Wayland ScreenCast portal on this
/// session without activating D-Bus services or prompting.
pub fn probe_portal_window_lens() -> bool {
    let display_server = crate::detect_display_server();
    if display_server != DisplayServer::Wayland {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        portal_window_lens_available(display_server, &live::probe_portal())
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Passively probes the XDG Desktop Portal on Linux without activating D-Bus services.
#[cfg(target_os = "linux")]
pub(crate) fn probe_portal_passive() -> LinuxPortalProbe {
    live::probe_portal()
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_screencast_properties(
    version: Option<u32>,
    available_source_types: Option<u32>,
    has_any_property: bool,
) -> PortalScreenCastProbe {
    if !has_any_property {
        return PortalScreenCastProbe::default();
    }
    PortalScreenCastProbe {
        present: true,
        version,
        supports_monitor_source: available_source_types.map(|bits| (bits & SOURCE_TYPE_MONITOR) != 0),
        supports_window_source: available_source_types.map(|bits| (bits & SOURCE_TYPE_WINDOW) != 0),
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_remote_desktop_properties(
    version: Option<u32>,
    available_device_types: Option<u32>,
    has_any_property: bool,
) -> PortalRemoteDesktopProbe {
    if !has_any_property {
        return PortalRemoteDesktopProbe::default();
    }
    let required = DEVICE_TYPE_KEYBOARD | DEVICE_TYPE_POINTER;
    PortalRemoteDesktopProbe {
        present: true,
        version,
        supports_eis: version.is_some_and(|v| v >= 2),
        supports_pointer_and_keyboard: available_device_types.map(|bits| (bits & required) == required),
    }
}

/// Resolves PipeWire Unix socket paths using the same `$PIPEWIRE_REMOTE` / `$PIPEWIRE_RUNTIME_DIR`
/// / `$XDG_RUNTIME_DIR` rules as `libpipewire`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn pipewire_socket_candidates(
    pipewire_remote: Option<&OsStr>,
    pipewire_runtime_dir: Option<&OsStr>,
    xdg_runtime_dir: Option<&OsStr>,
) -> Vec<PathBuf> {
    let runtime_dir = pipewire_runtime_dir
        .filter(|v| !v.is_empty())
        .or_else(|| xdg_runtime_dir.filter(|v| !v.is_empty()))
        .map(PathBuf::from);

    let raw_remotes: Vec<PathBuf> = match pipewire_remote.filter(|v| !v.is_empty()) {
        Some(raw) => match raw.to_str() {
            Some(text) => text.split(',').map(str::trim).filter(|s| !s.is_empty()).map(PathBuf::from).collect(),
            None => vec![PathBuf::from(raw)],
        },
        None => vec![PathBuf::from("pipewire-0")],
    };

    let mut candidates = Vec::with_capacity(raw_remotes.len());
    for entry in raw_remotes {
        if entry.is_absolute() {
            candidates.push(entry);
        } else if let Some(ref dir) = runtime_dir {
            candidates.push(dir.join(entry));
        }
    }
    candidates
}

fn push_unique(list: &mut Vec<String>, item: impl Into<String>) {
    let item = item.into();
    if !list.iter().any(|existing| existing == &item) {
        list.push(item);
    }
}

/// Evaluates structured capture, input, and audio readiness from collected display discovery, audio
/// inventory, and optional Linux runtime capability probes.
pub fn evaluate_platform_readiness(
    display_server: DisplayServer,
    input_backend: InputBackendKind,
    discovery: &DisplayDiscovery,
    audio_devices: &[AudioDeviceSummary],
    linux: Option<&LinuxCapabilities>,
) -> PlatformReadiness {
    let capture = evaluate_capture_readiness(display_server, discovery, linux);
    let input = evaluate_input_readiness(display_server, input_backend, discovery, linux);
    let audio = evaluate_audio_readiness(audio_devices, linux);
    PlatformReadiness { capture, input, audio }
}

fn evaluate_capture_readiness(
    display_server: DisplayServer,
    discovery: &DisplayDiscovery,
    linux: Option<&LinuxCapabilities>,
) -> ReadinessCheck {
    let displays = &discovery.displays;
    match display_server {
        DisplayServer::Wayland => {
            let Some(linux) = linux else {
                return ReadinessCheck {
                    status: ReadinessStatus::Unavailable,
                    summary: "Wayland capture probes unavailable".into(),
                    remediation: vec!["Run without video if needed: opendyv run --no-video".into()],
                };
            };

            let mut hard_issues = Vec::new();
            let mut soft_issues = Vec::new();
            let mut remediation = Vec::new();

            if displays.is_empty() {
                hard_issues.push("no Wayland outputs enumerated");
                push_unique(
                    &mut remediation,
                    "Verify Wayland outputs are active (echo \"$WAYLAND_DISPLAY\"), or run: opendyv run --no-video",
                );
            } else if discovery.coordinate_space != DisplayCoordinateSpace::Logical {
                hard_issues.push(
                    "native Wayland display discovery fell back to X11/$DISPLAY; Wayland Portal/PipeWire capture requires native Wayland outputs",
                );
                push_unique(
                    &mut remediation,
                    "Verify your Wayland compositor socket ($WAYLAND_DISPLAY / $XDG_RUNTIME_DIR), or run: opendyv run --no-video",
                );
            } else if !discovery.has_portal_layout() {
                hard_issues.push("native Wayland monitor layout cannot be verified");
                push_unique(&mut remediation, "Verify xdg-output geometry and the current display mode");
            }

            if !linux.portal.session_bus_available {
                hard_issues.push("D-Bus session bus unavailable");
                push_unique(
                    &mut remediation,
                    "Ensure a D-Bus user session bus is running: echo \"${DBUS_SESSION_BUS_ADDRESS:-$XDG_RUNTIME_DIR/bus}\"",
                );
            } else if !linux.portal.portal_service_running {
                if linux.portal.portal_service_activatable {
                    soft_issues
                        .push("XDG Desktop Portal is D-Bus-activatable but idle (ScreenCast pending activation)");
                    push_unique(&mut remediation, "systemctl --user start xdg-desktop-portal");
                } else {
                    hard_issues.push("org.freedesktop.portal.Desktop service not found on session bus");
                    push_unique(
                        &mut remediation,
                        "Install xdg-desktop-portal and a compositor backend (xdg-desktop-portal-gnome, xdg-desktop-portal-kde, or xdg-desktop-portal-wlr), then run: systemctl --user restart xdg-desktop-portal",
                    );
                }
            } else if !linux.portal.screencast.present {
                hard_issues.push("XDG Desktop Portal ScreenCast interface not present");
                push_unique(
                    &mut remediation,
                    "Install a ScreenCast portal backend (xdg-desktop-portal-gnome, xdg-desktop-portal-kde, or xdg-desktop-portal-wlr), then run: systemctl --user restart xdg-desktop-portal",
                );
            } else if linux.portal.screencast.supports_monitor_source == Some(false) {
                hard_issues.push("ScreenCast portal does not advertise monitor capture support");
                push_unique(
                    &mut remediation,
                    "Enable monitor sharing in your XDG Desktop Portal backend, or run: opendyv run --no-video",
                );
            }

            // Live Wayland capture obtains a PipeWire fd from the portal's `OpenPipeWireRemote`
            // rather than opening `$PIPEWIRE_REMOTE` directly, so a missing/inaccessible public
            // socket is reported as degraded/unverified rather than hard-unavailable when the
            // ScreenCast portal itself is present.
            if !linux.pipewire.socket_present {
                soft_issues
                    .push("public PipeWire socket not found (portal OpenPipeWireRemote unverified until capture)");
                push_unique(
                    &mut remediation,
                    "Verify PipeWire is active: systemctl --user status pipewire wireplumber",
                );
            } else if !linux.pipewire.socket_accessible {
                soft_issues.push(
                    "public PipeWire socket is not read/write accessible (portal OpenPipeWireRemote unverified until capture)",
                );
                push_unique(
                    &mut remediation,
                    "Verify PipeWire permissions: systemctl --user status pipewire wireplumber",
                );
            }

            if hard_issues.is_empty() && soft_issues.is_empty() {
                let version_note = linux.portal.screencast.version.map(|v| format!(" v{v}")).unwrap_or_default();
                return ReadinessCheck {
                    status: ReadinessStatus::Ready,
                    summary: format!(
                        "Wayland ScreenCast{version_note} + PipeWire socket present ({} display(s); portal remote verified at capture start)",
                        displays.len()
                    ),
                    remediation,
                };
            }

            if hard_issues.is_empty() {
                return ReadinessCheck {
                    status: ReadinessStatus::Degraded,
                    summary: format!("Wayland capture degraded: {}", soft_issues.join("; ")),
                    remediation,
                };
            }

            let mut all_issues = hard_issues;
            all_issues.extend(soft_issues);
            ReadinessCheck {
                status: ReadinessStatus::Unavailable,
                summary: format!("Wayland capture not ready: {}", all_issues.join("; ")),
                remediation,
            }
        }
        DisplayServer::X11 => {
            if let Some(linux) = linux {
                if !linux.x11.server_reachable {
                    return ReadinessCheck {
                        status: ReadinessStatus::Unavailable,
                        summary: "X11 server unreachable on $DISPLAY".into(),
                        remediation: vec![
                            "Verify your X11 display and access: echo \"$DISPLAY\" && xauth info && xdpyinfo >/dev/null"
                                .into(),
                            "Or run without screen capture: opendyv run --no-video".into(),
                        ],
                    };
                }
                if displays.is_empty() {
                    return ReadinessCheck {
                        status: ReadinessStatus::Unavailable,
                        summary: "X11 server reachable, but no active displays were enumerated".into(),
                        remediation: vec![
                            "Verify active X11 RandR outputs: xrandr --listmonitors".into(),
                            "Or run without screen capture: opendyv run --no-video".into(),
                        ],
                    };
                }
                if !discovery.geometry_authoritative {
                    return ReadinessCheck {
                        status: ReadinessStatus::Unavailable,
                        summary: "X11 display layout is not authoritative (missing single-output RandR geometry, overlapping origins, or nonzero screen); live X11 capture will reject it".into(),
                        remediation: vec![
                            "Verify single-output RandR geometry on screen 0: xrandr --listmonitors".into(),
                            "Or run without screen capture: opendyv run --no-video".into(),
                        ],
                    };
                }
                let transport =
                    if linux.x11.mit_shm_available { "MIT-SHM" } else { "GetImage fallback (MIT-SHM unavailable)" };
                ReadinessCheck {
                    status: ReadinessStatus::Ready,
                    summary: format!("X11 capture ready via {transport} ({} display(s))", displays.len()),
                    remediation: Vec::new(),
                }
            } else if displays.is_empty() {
                ReadinessCheck {
                    status: ReadinessStatus::Unavailable,
                    summary: "No X11 displays detected".into(),
                    remediation: vec!["Verify active X11 RandR outputs: xrandr --listmonitors".into()],
                }
            } else {
                ReadinessCheck {
                    status: ReadinessStatus::Ready,
                    summary: format!("X11 capture ready ({} display(s))", displays.len()),
                    remediation: Vec::new(),
                }
            }
        }
        DisplayServer::Headless => ReadinessCheck {
            status: ReadinessStatus::Unavailable,
            summary: "No graphical display server detected ($WAYLAND_DISPLAY and $DISPLAY unset)".into(),
            remediation: vec![
                "Run inside a Wayland or X11 session, or run without video: opendyv run --no-video --dry-run".into(),
            ],
        },
        DisplayServer::Windows => {
            if displays.is_empty() {
                ReadinessCheck {
                    status: ReadinessStatus::Unavailable,
                    summary: "No Windows displays detected".into(),
                    remediation: vec!["Run inside an interactive Windows desktop session or pass --no-video".into()],
                }
            } else {
                ReadinessCheck {
                    status: ReadinessStatus::Ready,
                    summary: format!("Windows GDI capture ready ({} display(s))", displays.len()),
                    remediation: Vec::new(),
                }
            }
        }
        DisplayServer::MacOS => {
            if displays.is_empty() {
                ReadinessCheck {
                    status: ReadinessStatus::Unavailable,
                    summary: "No macOS displays detected".into(),
                    remediation: vec![
                        "Grant Screen Recording permission in System Settings -> Privacy & Security".into(),
                    ],
                }
            } else {
                ReadinessCheck {
                    status: ReadinessStatus::Ready,
                    summary: format!("macOS CoreGraphics capture ready ({} display(s))", displays.len()),
                    remediation: Vec::new(),
                }
            }
        }
    }
}

fn evaluate_perfuncted_readiness(
    display_server: DisplayServer,
    discovery: &DisplayDiscovery,
    linux: &LinuxCapabilities,
) -> ReadinessCheck {
    let mut issues = Vec::new();
    let mut remediation = Vec::new();

    if !linux.perfuncted.binary_found {
        issues.push("`pf` executable not found on PATH");
        let min_ver = if display_server == DisplayServer::Wayland { "2.3.1" } else { "2.3.0" };
        push_unique(
            &mut remediation,
            format!("Install Perfuncted {min_ver}+ (`pf` on PATH) or unset OPENDYV_INPUT_BACKEND"),
        );
    }
    if linux.ydotool.uinput.writable {
        issues.push("/dev/uinput is writable (Perfuncted requires a session without writable /dev/uinput)");
        push_unique(
            &mut remediation,
            "Revoke /dev/uinput write access for this session or unset OPENDYV_INPUT_BACKEND",
        );
    }

    match display_server {
        DisplayServer::Wayland => {
            if linux.session.wayland_socket_inherited {
                issues.push("inherited WAYLAND_SOCKET is set (Perfuncted requires a named WAYLAND_DISPLAY socket)");
                push_unique(
                    &mut remediation,
                    "Run with a named WAYLAND_DISPLAY socket (without WAYLAND_SOCKET) or unset OPENDYV_INPUT_BACKEND",
                );
            } else if !linux.session.wayland_named_socket_present {
                issues.push("named Wayland display socket is unavailable ($WAYLAND_DISPLAY / $XDG_RUNTIME_DIR)");
                push_unique(
                    &mut remediation,
                    "Verify WAYLAND_DISPLAY and XDG_RUNTIME_DIR point to a live Wayland socket",
                );
            }
            if discovery.primary_for_input_backend(InputBackendKind::LinuxPerfuncted).is_err() {
                issues.push("Wayland display layout geometry is not authoritative for live input");
                push_unique(
                    &mut remediation,
                    "Verify Wayland xdg-output geometry, or run read-only: opendyv run --dry-run",
                );
            } else if discovery.displays.len() != 1
                || discovery.displays[0].x != 0
                || discovery.displays[0].y != 0
                || (discovery.displays[0].scale_factor - 1.0).abs() > 1e-4
            {
                issues.push("Perfuncted Wayland requires exactly one unscaled output at origin (0,0)");
                push_unique(
                    &mut remediation,
                    "Use one unscaled output at (0,0) for Perfuncted Wayland or unset OPENDYV_INPUT_BACKEND",
                );
            }
        }
        DisplayServer::X11 => {
            if !linux.x11.server_reachable {
                issues.push("X11 server unreachable on $DISPLAY");
                push_unique(
                    &mut remediation,
                    "Verify your X11 display and access: echo \"$DISPLAY\" && xauth info && xdpyinfo >/dev/null",
                );
            } else if discovery.primary_for_input_backend(InputBackendKind::LinuxPerfuncted).is_err() {
                issues.push("X11 display layout geometry is not authoritative for live input");
                push_unique(&mut remediation, "Verify single-output RandR geometry on screen 0: xrandr --listmonitors");
            }
        }
        _ => {
            issues.push("Perfuncted requires an X11 or native Wayland session");
        }
    }

    if !issues.is_empty() {
        return ReadinessCheck {
            status: ReadinessStatus::Unavailable,
            summary: format!("Perfuncted input backend not ready: {}", issues.join("; ")),
            remediation,
        };
    }

    let min_ver = if display_server == DisplayServer::Wayland { "2.3.1+" } else { "2.3.0+" };
    let extra =
        if display_server == DisplayServer::Wayland { " and wlroots virtual-input protocol support" } else { "" };
    ReadinessCheck {
        status: ReadinessStatus::Degraded,
        summary: format!(
            "Perfuncted (`pf`) local prerequisites met on {display_server:?}; `pf` {min_ver} version{extra} remain unverified until execution"
        ),
        remediation: vec![format!(
            "Check Perfuncted CLI version: pf version (requires {min_ver}; compositor support is verified on live execution)"
        )],
    }
}

fn evaluate_input_readiness(
    display_server: DisplayServer,
    input_backend: InputBackendKind,
    discovery: &DisplayDiscovery,
    linux: Option<&LinuxCapabilities>,
) -> ReadinessCheck {
    let layout_authoritative = discovery.primary_for_input_backend(input_backend).is_ok();

    match display_server {
        DisplayServer::Wayland => {
            let Some(linux) = linux else {
                return ReadinessCheck {
                    status: ReadinessStatus::Unavailable,
                    summary: "Wayland input probes unavailable".into(),
                    remediation: vec!["Run read-only with: opendyv run --dry-run".into()],
                };
            };

            if input_backend == InputBackendKind::LinuxPerfuncted {
                return evaluate_perfuncted_readiness(display_server, discovery, linux);
            }

            match input_backend {
                InputBackendKind::LinuxGhost => ghost_tools().0,
                InputBackendKind::LinuxWaylandPortal => {
                    if !layout_authoritative {
                        return ReadinessCheck {
                            status: ReadinessStatus::Unavailable,
                            summary: "Wayland Portal/EIS available, but display layout geometry is not authoritative for live input targeting".into(),
                            remediation: vec![
                                "Verify native Wayland xdg-output geometry (no X11 fallback), or run read-only: opendyv run --dry-run".into(),
                            ],
                        };
                    }
                    let detail = if linux.portal.libei_socket_reachable {
                        "Wayland EIS input ready via $LIBEI_SOCKET".to_string()
                    } else {
                        let ver = linux.portal.remote_desktop.version.map(|v| format!(" v{v}")).unwrap_or_default();
                        format!("Wayland RemoteDesktop{ver} portal + EIS ready")
                    };
                    ReadinessCheck { status: ReadinessStatus::Ready, summary: detail, remediation: Vec::new() }
                }
                InputBackendKind::LinuxYdotool => {
                    let Ok(primary) = discovery.primary_for_input_backend(input_backend) else {
                        return ReadinessCheck {
                            status: ReadinessStatus::Unavailable,
                            summary: "Wayland ydotool 1.x fallback available, but display layout geometry is not authoritative for live input targeting".into(),
                            remediation: vec![
                                "Verify native Wayland xdg-output geometry (no X11 fallback), or run read-only: opendyv run --dry-run".into(),
                            ],
                        };
                    };
                    #[cfg(any(target_os = "linux", test))]
                    if crate::ydotool::resolve_ydotool_point(&primary, 0.0, 0.0).is_err() {
                        return ReadinessCheck {
                            status: ReadinessStatus::Degraded,
                            summary: "Wayland ydotool 1.x fallback is reachable, but absolute pointer input is rejected on scaled displays with a non-zero origin".into(),
                            remediation: vec![
                                "Move the primary display to origin (0,0), use scale 1.0, or enable XDG Desktop Portal RemoteDesktop v2+ (EIS)".into(),
                            ],
                        };
                    }
                    #[cfg(not(any(target_os = "linux", test)))]
                    let _ = primary;
                    if linux.portal.is_activatable_idle() && !linux.portal.libei_socket_reachable {
                        return ReadinessCheck {
                            status: ReadinessStatus::Degraded,
                            summary: "Wayland ydotool 1.x fallback is ready, but XDG Desktop Portal is D-Bus-activatable and idle (live sessions may activate and prefer RemoteDesktop EIS)".into(),
                            remediation: vec![
                                "Start the portal to verify RemoteDesktop EIS availability: systemctl --user start xdg-desktop-portal".into(),
                            ],
                        };
                    }
                    ReadinessCheck {
                        status: ReadinessStatus::Ready,
                        summary: "Wayland input ready via ydotool 1.x fallback (ydotoold socket reachable)".into(),
                        remediation: Vec::new(),
                    }
                }
                InputBackendKind::Enigo => ReadinessCheck {
                    status: ReadinessStatus::Degraded,
                    summary: "Wayland input forced to XTest (enigo); native Wayland surfaces may ignore XWayland input"
                        .into(),
                    remediation: vec![
                        "Enable XDG Desktop Portal RemoteDesktop v2+ (EIS) or start ydotoold with ydotool 1.x".into(),
                    ],
                },
                InputBackendKind::Unavailable | InputBackendKind::DryRun | InputBackendKind::LinuxPerfuncted => {
                    let mut issues = Vec::new();
                    let mut remediation = Vec::new();
                    let portal_pending = linux.portal.is_activatable_idle();

                    if !linux.portal.session_bus_available {
                        issues.push("D-Bus session bus unavailable");
                    } else if portal_pending {
                        issues.push("XDG Desktop Portal is D-Bus-activatable but idle (RemoteDesktop v2+ EIS pending activation)");
                        push_unique(&mut remediation, "systemctl --user start xdg-desktop-portal");
                    } else if !linux.portal.remote_desktop.present {
                        issues.push("RemoteDesktop portal interface absent");
                    } else if !linux.portal.remote_desktop.supports_eis {
                        issues.push("RemoteDesktop portal is below v2 (EIS unsupported)");
                    } else if linux.portal.remote_desktop.supports_pointer_and_keyboard == Some(false) {
                        issues.push("RemoteDesktop portal lacks pointer+keyboard support");
                    }

                    if linux.ydotool.socket_reachable {
                        if !linux.ydotool.binary_found {
                            issues.push("ydotoold socket reachable but `ydotool` CLI missing from PATH");
                            push_unique(&mut remediation, "Install ydotool 1.x CLI so `ydotool` is on PATH");
                        } else if linux.ydotool.cli_compatible == Some(false) {
                            issues.push("`ydotool` CLI is incompatible (requires 1.x with --absolute and --wheel)");
                            push_unique(
                                &mut remediation,
                                "Upgrade ydotool to 1.x (verify: ydotool mousemove --help | grep -E -- '--absolute|--wheel')",
                            );
                        }
                    } else {
                        if linux.ydotool.socket_present {
                            issues.push("ydotoold socket exists but is unreachable");
                        } else {
                            issues.push("ydotoold socket not reachable");
                        }

                        if !linux.ydotool.uinput.exists {
                            issues.push("/dev/uinput missing");
                            push_unique(&mut remediation, "sudo modprobe uinput");
                        } else if !linux.ydotool.uinput.writable {
                            issues.push("/dev/uinput not writable by current user");
                            push_unique(
                                &mut remediation,
                                "Grant /dev/uinput access (e.g. sudo usermod -aG input \"$USER\" and reload udev rules), then start ydotoold: ydotoold --socket-path \"${XDG_RUNTIME_DIR:-/tmp}/.ydotool_socket\"",
                            );
                        } else {
                            push_unique(
                                &mut remediation,
                                "ydotoold --socket-path \"${XDG_RUNTIME_DIR:-/tmp}/.ydotool_socket\"",
                            );
                        }
                        if !linux.ydotool.binary_found {
                            issues.push("`ydotool` binary not found on PATH");
                            push_unique(
                                &mut remediation,
                                "Install ydotool 1.x (or enable XDG Desktop Portal RemoteDesktop v2+ EIS)",
                            );
                        }
                    }

                    push_unique(&mut remediation, "Or run read-only without input injection: opendyv run --dry-run");

                    let status = if portal_pending { ReadinessStatus::Degraded } else { ReadinessStatus::Unavailable };
                    let prefix = if portal_pending {
                        "Wayland input backend pending portal activation"
                    } else {
                        "No Wayland input backend available"
                    };
                    ReadinessCheck { status, summary: format!("{prefix}: {}", issues.join("; ")), remediation }
                }
            }
        }
        DisplayServer::X11 => {
            if let Some(linux) = linux {
                if input_backend == InputBackendKind::LinuxPerfuncted {
                    return evaluate_perfuncted_readiness(display_server, discovery, linux);
                }
                if !linux.x11.server_reachable {
                    return ReadinessCheck {
                        status: ReadinessStatus::Unavailable,
                        summary: "X11 input unavailable: X11 server unreachable on $DISPLAY".into(),
                        remediation: vec![
                            "Verify your X11 display and access: echo \"$DISPLAY\" && xauth info && xdpyinfo >/dev/null"
                                .into(),
                            "Or run read-only without input injection: opendyv run --dry-run".into(),
                        ],
                    };
                }
                if !linux.x11.xtest_available {
                    return ReadinessCheck {
                        status: ReadinessStatus::Unavailable,
                        summary: "X11 input unavailable: XTEST extension is not enabled on the X11 server".into(),
                        remediation: vec![
                            "Enable the XTEST extension in your X11 server (check: xdpyinfo | grep -i xtest)".into(),
                            "Or run read-only without input injection: opendyv run --dry-run".into(),
                        ],
                    };
                }
                if !layout_authoritative {
                    return ReadinessCheck {
                        status: ReadinessStatus::Unavailable,
                        summary: "X11 XTEST is available, but display layout geometry is not authoritative for live input targeting".into(),
                        remediation: vec![
                            "Verify single-output RandR geometry on screen 0: xrandr --listmonitors".into(),
                            "Or run read-only without input injection: opendyv run --dry-run".into(),
                        ],
                    };
                }
                ReadinessCheck {
                    status: ReadinessStatus::Ready,
                    summary: "X11 input ready via XTEST (enigo)".into(),
                    remediation: Vec::new(),
                }
            } else {
                ReadinessCheck {
                    status: ReadinessStatus::Ready,
                    summary: "X11 input configured via XTEST (enigo)".into(),
                    remediation: Vec::new(),
                }
            }
        }
        DisplayServer::Headless => ReadinessCheck {
            status: ReadinessStatus::Unavailable,
            summary: "Live input injection unavailable in headless session".into(),
            remediation: vec!["Use dry-run mode on headless hosts: opendyv run --no-video --dry-run".into()],
        },
        DisplayServer::Windows => ReadinessCheck {
            status: ReadinessStatus::Ready,
            summary: "Windows input ready via SendInput (enigo)".into(),
            remediation: Vec::new(),
        },
        DisplayServer::MacOS => ReadinessCheck {
            status: ReadinessStatus::Ready,
            summary: "macOS input configured via CGEvent (enigo; requires Accessibility permission)".into(),
            remediation: Vec::new(),
        },
    }
}

fn evaluate_audio_readiness(audio_devices: &[AudioDeviceSummary], linux: Option<&LinuxCapabilities>) -> ReadinessCheck {
    let is_linux = linux.is_some();
    let inputs = audio_devices.iter().filter(|d| d.is_input).count();
    let outputs = audio_devices.iter().filter(|d| !d.is_input).count();

    if inputs > 0 && outputs > 0 {
        if let Some(linux) = linux
            && (linux.audio.accessible_input_nodes == 0 || linux.audio.accessible_output_nodes == 0)
        {
            return ReadinessCheck {
                status: ReadinessStatus::Degraded,
                summary: format!(
                    "{inputs} input, {outputs} output kernel PCM device(s) listed in /proc/asound/pcm, but /dev/snd device nodes are absent or inaccessible (audio usability unverified)"
                ),
                remediation: vec![
                    "Verify /dev/snd permissions or PipeWire/PulseAudio audio access: ls -la /dev/snd && pactl info"
                        .into(),
                ],
            };
        }
        ReadinessCheck {
            status: ReadinessStatus::Ready,
            summary: format!("{inputs} input, {outputs} output audio device(s) detected"),
            remediation: Vec::new(),
        }
    } else if inputs > 0 || outputs > 0 {
        let missing = if inputs == 0 { "input (microphone)" } else { "output (speaker)" };
        let mut remediation = Vec::new();
        if is_linux {
            remediation
                .push("Check PipeWire/PulseAudio devices: pactl list short sources && pactl list short sinks".into());
        }
        ReadinessCheck {
            status: ReadinessStatus::Degraded,
            summary: format!("{inputs} input, {outputs} output audio device(s) detected (missing {missing})"),
            remediation,
        }
    } else if linux.is_some_and(|l| l.pipewire.socket_present && l.pipewire.socket_accessible) {
        ReadinessCheck {
            status: ReadinessStatus::Degraded,
            summary: "No local ALSA hardware PCM devices detected (PipeWire socket is present; virtual audio devices are not opened by non-mutating doctor)".into(),
            remediation: vec![
                "Inspect active PipeWire/PulseAudio audio streams: pactl list short sources && pactl list short sinks"
                    .into(),
            ],
        }
    } else {
        let mut remediation = Vec::new();
        if is_linux {
            remediation.push(
                "Start PipeWire/PulseAudio or verify ALSA devices: systemctl --user enable --now pipewire pipewire-pulse && pactl info"
                    .into(),
            );
        }
        ReadinessCheck {
            status: ReadinessStatus::Unavailable,
            summary: "No audio input or output devices detected".into(),
            remediation,
        }
    }
}

#[cfg(target_os = "linux")]
mod live {
    use std::collections::HashMap;
    use std::ffi::{CString, OsStr};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::FileTypeExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use x11rb::connection::Connection;
    use x11rb::protocol::xproto;

    use super::{
        LinuxAudioProbe, LinuxCapabilities, LinuxPerfunctedProbe, LinuxPipeWireProbe, LinuxPortalProbe,
        LinuxSessionProbe, LinuxUinputProbe, LinuxX11Probe, LinuxYdotoolProbe, parse_remote_desktop_properties,
        parse_screencast_properties, pipewire_socket_candidates, sanitize_session_type,
    };
    use crate::DisplayServer;
    use crate::display;
    use crate::wayland_portal;
    use crate::ydotool;

    const PORTAL_BUS_NAME: &str = "org.freedesktop.portal.Desktop";
    const PORTAL_OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
    const PORTAL_SCREENCAST_IFACE: &str = "org.freedesktop.portal.ScreenCast";
    const PORTAL_REMOTE_DESKTOP_IFACE: &str = "org.freedesktop.portal.RemoteDesktop";
    const DBUS_BUS_NAME: &str = "org.freedesktop.DBus";
    const DBUS_OBJECT_PATH: &str = "/org/freedesktop/DBus";
    const DBUS_PROPERTIES_IFACE: &str = "org.freedesktop.DBus.Properties";

    const PORTAL_PROBE_TIMEOUT: Duration = Duration::from_millis(750);
    const LIBEI_SOCKET_PROBE_TIMEOUT: Duration = Duration::from_millis(200);
    const YDOTOOL_SOCKET_PROBE_TIMEOUT: Duration = Duration::from_millis(200);
    const X11_PROBE_TIMEOUT: Duration = Duration::from_millis(750);
    const MAX_IN_FLIGHT_PROBES: usize = 2;

    static IN_FLIGHT_DOCTOR_PORTAL_PROBES: AtomicUsize = AtomicUsize::new(0);

    struct ProbeSlotGuard;

    impl Drop for ProbeSlotGuard {
        fn drop(&mut self) {
            IN_FLIGHT_DOCTOR_PORTAL_PROBES.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn acquire_probe_slot() -> Option<ProbeSlotGuard> {
        let mut current = IN_FLIGHT_DOCTOR_PORTAL_PROBES.load(Ordering::Acquire);
        loop {
            if current >= MAX_IN_FLIGHT_PROBES {
                return None;
            }
            match IN_FLIGHT_DOCTOR_PORTAL_PROBES.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(ProbeSlotGuard),
                Err(actual) => current = actual,
            }
        }
    }

    fn is_socket_file(path: &Path) -> bool {
        std::fs::metadata(path).map(|m| m.file_type().is_socket()).unwrap_or(false)
    }

    fn faccess_mode(path: &Path, mode: libc::c_int) -> bool {
        let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: `c_path` is a valid NUL-terminated path; `faccessat` performs a read-only permission check.
        unsafe { libc::faccessat(libc::AT_FDCWD, c_path.as_ptr(), mode, libc::AT_EACCESS) == 0 }
    }

    fn has_session_dbus_hint(dbus_addr: Option<&OsStr>, xdg_runtime_dir: Option<&OsStr>) -> bool {
        if dbus_addr.is_some_and(|v| !v.is_empty()) {
            return true;
        }
        if let Some(runtime_dir) = xdg_runtime_dir.filter(|v| !v.is_empty()) {
            return is_socket_file(&PathBuf::from(runtime_dir).join("bus"));
        }
        false
    }

    fn resolve_wayland_named_socket(
        wayland_display: Option<&OsStr>,
        xdg_runtime_dir: Option<&OsStr>,
    ) -> Option<PathBuf> {
        let display = wayland_display.filter(|v| !v.is_empty())?;
        let path = PathBuf::from(display);
        if path.is_absolute() {
            Some(path)
        } else {
            let runtime = xdg_runtime_dir.filter(|v| !v.is_empty()).map(PathBuf::from).filter(|d| d.is_absolute())?;
            Some(runtime.join(path))
        }
    }

    pub(crate) fn probe_linux_capabilities(display_server: DisplayServer, audio: LinuxAudioProbe) -> LinuxCapabilities {
        let session = probe_session();
        let portal = probe_portal();
        let pipewire = probe_pipewire();
        let x11 = probe_x11(session.x11_display_set);
        let ydotool = probe_ydotool(display_server);
        let perfuncted = probe_perfuncted();

        LinuxCapabilities { session, portal, pipewire, x11, ydotool, perfuncted, audio }
    }

    fn probe_session() -> LinuxSessionProbe {
        let xdg_session_type = sanitize_session_type(std::env::var("XDG_SESSION_TYPE").ok().as_deref());
        let wayland_socket_inherited = std::env::var_os("WAYLAND_SOCKET").is_some_and(|v| !v.is_empty());
        let wayland_display = std::env::var_os("WAYLAND_DISPLAY");
        let xdg_runtime_dir = std::env::var_os("XDG_RUNTIME_DIR");
        let wayland_named_socket_present =
            resolve_wayland_named_socket(wayland_display.as_deref(), xdg_runtime_dir.as_deref())
                .is_some_and(|p| is_socket_file(&p));
        let wayland_display_set = wayland_display.is_some_and(|v| !v.is_empty())
            || wayland_socket_inherited
            || display::has_inherited_wayland_connection();
        let x11_display_set = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        LinuxSessionProbe {
            xdg_session_type,
            wayland_display_set,
            wayland_socket_inherited,
            wayland_named_socket_present,
            x11_display_set,
        }
    }

    pub(super) fn probe_portal() -> LinuxPortalProbe {
        let libei_socket_reachable = wayland_portal::resolve_libei_socket_path(
            std::env::var_os("LIBEI_SOCKET").as_deref(),
            std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
        )
        .is_some_and(|path| {
            wayland_portal::connect_unix_stream_with_timeout(&path, LIBEI_SOCKET_PROBE_TIMEOUT).is_ok()
        });

        let dbus_addr = std::env::var_os("DBUS_SESSION_BUS_ADDRESS");
        let xdg_runtime_dir = std::env::var_os("XDG_RUNTIME_DIR");
        if !has_session_dbus_hint(dbus_addr.as_deref(), xdg_runtime_dir.as_deref()) {
            return LinuxPortalProbe { libei_socket_reachable, ..LinuxPortalProbe::default() };
        }

        let Some(slot) = acquire_probe_slot() else {
            return LinuxPortalProbe { libei_socket_reachable, ..LinuxPortalProbe::default() };
        };

        let (tx, rx) = mpsc::channel::<LinuxPortalProbe>();
        let spawned = std::thread::Builder::new().name("opendyv-doctor-portal-probe".into()).spawn(move || {
            let _slot = slot;
            let result = probe_portal_dbus_blocking(PORTAL_PROBE_TIMEOUT, libei_socket_reachable);
            let _ = tx.send(result);
        });
        if spawned.is_err() {
            return LinuxPortalProbe { libei_socket_reachable, ..LinuxPortalProbe::default() };
        }

        rx.recv_timeout(PORTAL_PROBE_TIMEOUT)
            .unwrap_or(LinuxPortalProbe { libei_socket_reachable, ..LinuxPortalProbe::default() })
    }

    pub(super) async fn probe_portal_on_connection(
        conn: &ashpd::zbus::Connection,
        libei_socket_reachable: bool,
    ) -> LinuxPortalProbe {
        let mut out =
            LinuxPortalProbe { session_bus_available: true, libei_socket_reachable, ..LinuxPortalProbe::default() };

        // Read activatable service names without starting any service.
        if let Ok(reply) = conn
            .call_method(Some(DBUS_BUS_NAME), DBUS_OBJECT_PATH, Some(DBUS_BUS_NAME), "ListActivatableNames", &())
            .await
            && let Ok(names) = reply.body().deserialize::<Vec<String>>()
        {
            out.portal_service_activatable = names.iter().any(|n| n == PORTAL_BUS_NAME);
        }

        // Check whether the portal already has a live bus owner so GetAll never auto-activates it.
        let owner = match conn
            .call_method(
                Some(DBUS_BUS_NAME),
                DBUS_OBJECT_PATH,
                Some(DBUS_BUS_NAME),
                "GetNameOwner",
                &(PORTAL_BUS_NAME,),
            )
            .await
        {
            Ok(reply) => reply.body().deserialize::<String>().ok(),
            Err(_) => None,
        };

        let Some(owner) = owner.filter(|s| !s.is_empty()) else {
            return out;
        };
        out.portal_service_running = true;

        // Query ScreenCast and RemoteDesktop properties directly on the unique owner name.
        if let Some(props) = get_portal_properties(conn, &owner, PORTAL_SCREENCAST_IFACE).await {
            let version = props.get("version").and_then(|v| u32::try_from(v).ok());
            let sources = props.get("AvailableSourceTypes").and_then(|v| u32::try_from(v).ok());
            out.screencast = parse_screencast_properties(version, sources, !props.is_empty());
        }

        if let Some(props) = get_portal_properties(conn, &owner, PORTAL_REMOTE_DESKTOP_IFACE).await {
            let version = props.get("version").and_then(|v| u32::try_from(v).ok());
            let devices = props.get("AvailableDeviceTypes").and_then(|v| u32::try_from(v).ok());
            out.remote_desktop = parse_remote_desktop_properties(version, devices, !props.is_empty());
        }

        out
    }

    fn probe_portal_dbus_blocking(timeout: Duration, libei_socket_reachable: bool) -> LinuxPortalProbe {
        let fallback = LinuxPortalProbe { libei_socket_reachable, ..LinuxPortalProbe::default() };
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_io().enable_time().build() else {
            return fallback;
        };

        let probed = rt.block_on(async move {
            let future = async move {
                // Fresh per-probe zbus connection so we never populate ashpd's process-global OnceLock.
                let conn = ashpd::zbus::Connection::session().await.ok()?;
                Some(probe_portal_on_connection(&conn, libei_socket_reachable).await)
            };

            tokio::time::timeout(timeout, future).await.ok().flatten()
        });

        probed.unwrap_or(fallback)
    }

    async fn get_portal_properties(
        conn: &ashpd::zbus::Connection,
        unique_owner: &str,
        iface: &str,
    ) -> Option<HashMap<String, ashpd::zbus::OwnedVariant>> {
        let reply = conn
            .call_method(Some(unique_owner), PORTAL_OBJECT_PATH, Some(DBUS_PROPERTIES_IFACE), "GetAll", &(iface,))
            .await
            .ok()?;
        reply.body().deserialize::<HashMap<String, ashpd::zbus::OwnedVariant>>().ok()
    }

    fn probe_pipewire() -> LinuxPipeWireProbe {
        probe_pipewire_from(
            std::env::var_os("PIPEWIRE_REMOTE").as_deref(),
            std::env::var_os("PIPEWIRE_RUNTIME_DIR").as_deref(),
            std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
        )
    }

    /// Inspects PipeWire socket presence and read/write permissions without calling `connect()`,
    /// so systemd `pipewire.socket` activation is never triggered on idle hosts.
    pub(super) fn probe_pipewire_from(
        pipewire_remote: Option<&OsStr>,
        pipewire_runtime_dir: Option<&OsStr>,
        xdg_runtime_dir: Option<&OsStr>,
    ) -> LinuxPipeWireProbe {
        let candidates = pipewire_socket_candidates(pipewire_remote, pipewire_runtime_dir, xdg_runtime_dir);
        let mut socket_present = false;
        for path in candidates {
            if is_socket_file(&path) {
                socket_present = true;
                if faccess_mode(&path, libc::R_OK | libc::W_OK) {
                    return LinuxPipeWireProbe { socket_present: true, socket_accessible: true };
                }
            }
        }
        LinuxPipeWireProbe { socket_present, socket_accessible: false }
    }

    pub(super) fn probe_x11_extensions_on_connection<C: Connection>(conn: &C) -> (bool, bool) {
        let xtest = xproto::query_extension(conn, b"XTEST")
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|reply| reply.present);
        let mit_shm = xproto::query_extension(conn, b"MIT-SHM")
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|reply| reply.present);
        (xtest, mit_shm)
    }

    fn probe_x11(display_set: bool) -> LinuxX11Probe {
        if !display_set {
            return LinuxX11Probe::default();
        }
        let deadline = Instant::now() + X11_PROBE_TIMEOUT;
        match display::x11::connect_x11_with_deadline(deadline) {
            Ok((conn, _screen, _shared_deadline)) => {
                let (xtest_available, mit_shm_available) = probe_x11_extensions_on_connection(&conn);
                LinuxX11Probe { display_set: true, server_reachable: true, xtest_available, mit_shm_available }
            }
            Err(_) => LinuxX11Probe {
                display_set: true,
                server_reachable: false,
                xtest_available: false,
                mit_shm_available: false,
            },
        }
    }

    pub(super) fn probe_uinput_at(path: &Path) -> LinuxUinputProbe {
        let exists = std::fs::metadata(path).is_ok();
        if !exists {
            return LinuxUinputProbe::default();
        }
        let readable = faccess_mode(path, libc::R_OK);
        let writable = faccess_mode(path, libc::W_OK);
        LinuxUinputProbe { exists: true, readable, writable }
    }

    fn probe_ydotool(display_server: DisplayServer) -> LinuxYdotoolProbe {
        let binary_found = ydotool::find_executable_on_path("ydotool").is_some();
        let env_socket = std::env::var_os("YDOTOOL_SOCKET");
        let xdg_runtime_dir = std::env::var_os("XDG_RUNTIME_DIR");
        let candidates = ydotool::ydotool_socket_candidates(env_socket.as_deref(), xdg_runtime_dir.as_deref());
        let socket_present = candidates.iter().any(|p| is_socket_file(p));
        let reachable_socket = ydotool::find_reachable_ydotoold_socket_from(
            env_socket.as_deref(),
            xdg_runtime_dir.as_deref(),
            YDOTOOL_SOCKET_PROBE_TIMEOUT,
        );
        let socket_reachable = reachable_socket.is_some();
        // Only invoke `ydotool mousemove --help` on Wayland sessions where ydotool can be selected.
        let cli_compatible = if display_server == DisplayServer::Wayland && binary_found {
            reachable_socket.as_deref().map(ydotool::is_supported_ydotool_cli_available)
        } else {
            None
        };
        let uinput = probe_uinput_at(Path::new("/dev/uinput"));

        LinuxYdotoolProbe { binary_found, socket_present, socket_reachable, cli_compatible, uinput }
    }

    fn probe_perfuncted() -> LinuxPerfunctedProbe {
        let selected = std::env::var("OPENDYV_INPUT_BACKEND").as_deref() == Ok("perfuncted");
        let binary_found = ydotool::find_executable_on_path("pf").is_some();
        LinuxPerfunctedProbe { selected, binary_found }
    }
}

#[cfg(target_os = "linux")]
pub(crate) use live::probe_linux_capabilities;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::display::DisplayInfo;

    #[test]
    fn ghost_checks_only_required_binaries_and_reports_optional_scope_support() {
        let (check, scope) = ghost_prerequisites(|name| matches!(name, "sway" | "dbus-daemon"));
        assert_eq!(check.status, ReadinessStatus::Ready);
        assert!(!scope);
        for missing in ["sway", "dbus-daemon"] {
            let (check, scope) = ghost_prerequisites(|name| name != missing);
            assert_eq!(check.status, ReadinessStatus::Unavailable);
            assert!(check.summary.contains(missing));
            assert!(scope);
        }
    }

    fn sample_display() -> DisplayInfo {
        DisplayInfo {
            id: 1,
            name: "DP-1".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary: true,
        }
    }

    fn authoritative_discovery(space: DisplayCoordinateSpace) -> DisplayDiscovery {
        DisplayDiscovery {
            displays: vec![sample_display()],
            coordinate_space: space,
            physical_sizes: BTreeMap::new(),
            geometry_authoritative: true,
            wayland_hidpi_geometry_authoritative: false,
        }
    }

    fn inventory_only_discovery(space: DisplayCoordinateSpace) -> DisplayDiscovery {
        DisplayDiscovery {
            displays: vec![sample_display()],
            coordinate_space: space,
            physical_sizes: BTreeMap::new(),
            geometry_authoritative: false,
            wayland_hidpi_geometry_authoritative: false,
        }
    }

    fn empty_discovery(space: DisplayCoordinateSpace) -> DisplayDiscovery {
        DisplayDiscovery {
            displays: Vec::new(),
            coordinate_space: space,
            physical_sizes: BTreeMap::new(),
            geometry_authoritative: false,
            wayland_hidpi_geometry_authoritative: false,
        }
    }

    fn sample_audio_both() -> Vec<AudioDeviceSummary> {
        vec![
            AudioDeviceSummary { name: "Built-in Mic".into(), is_input: true, is_default: true },
            AudioDeviceSummary { name: "Built-in Speaker".into(), is_input: false, is_default: true },
        ]
    }

    #[test]
    fn sanitize_session_type_strips_control_chars_and_normalizes_case() {
        assert_eq!(sanitize_session_type(Some("Wayland\n")), Some("wayland".into()));
        assert_eq!(sanitize_session_type(Some(" X11 ")), Some("x11".into()));
        assert_eq!(sanitize_session_type(Some("wayland\x1b[31m")), Some("wayland31m".into()));
        assert_eq!(sanitize_session_type(Some("   ")), None);
        assert_eq!(sanitize_session_type(None), None);
    }

    #[test]
    fn pipewire_socket_candidates_follow_libpipewire_env_precedence() {
        assert_eq!(
            pipewire_socket_candidates(None, None, Some(OsStr::new("/run/user/1000"))),
            vec![PathBuf::from("/run/user/1000/pipewire-0")]
        );
        assert_eq!(
            pipewire_socket_candidates(None, Some(OsStr::new("/run/pipewire")), Some(OsStr::new("/run/user/1000")),),
            vec![PathBuf::from("/run/pipewire/pipewire-0")]
        );
        assert_eq!(
            pipewire_socket_candidates(
                Some(OsStr::new("pipewire-1, /custom/pw.sock , ")),
                None,
                Some(OsStr::new("/run/user/1000")),
            ),
            vec![PathBuf::from("/run/user/1000/pipewire-1"), PathBuf::from("/custom/pw.sock")]
        );
        assert_eq!(pipewire_socket_candidates(None, None, None), Vec::<PathBuf>::new());
    }

    #[test]
    fn portal_property_parsers_extract_screencast_and_remote_desktop_capabilities() {
        let sc = parse_screencast_properties(Some(4), Some(1), true);
        assert!(sc.present);
        assert_eq!(sc.version, Some(4));
        assert_eq!(sc.supports_monitor_source, Some(true));

        let sc_window_only = parse_screencast_properties(Some(4), Some(2), true);
        assert!(sc_window_only.present);
        assert_eq!(sc_window_only.supports_monitor_source, Some(false));

        let sc_absent = parse_screencast_properties(None, None, false);
        assert!(!sc_absent.present);
        assert_eq!(sc_absent.version, None);

        let rd_v2 = parse_remote_desktop_properties(Some(2), Some(3), true);
        assert!(rd_v2.present);
        assert!(rd_v2.supports_eis);
        assert_eq!(rd_v2.supports_pointer_and_keyboard, Some(true));

        let rd_v1 = parse_remote_desktop_properties(Some(1), Some(3), true);
        assert!(rd_v1.present);
        assert!(!rd_v1.supports_eis);
        assert_eq!(rd_v1.supports_pointer_and_keyboard, Some(true));

        let rd_kbd_only = parse_remote_desktop_properties(Some(2), Some(1), true);
        assert!(rd_kbd_only.present);
        assert!(rd_kbd_only.supports_eis);
        assert_eq!(rd_kbd_only.supports_pointer_and_keyboard, Some(false));
    }

    #[test]
    fn wayland_ready_when_portal_screencast_pipewire_and_eis_are_present() {
        let linux = LinuxCapabilities {
            session: LinuxSessionProbe {
                xdg_session_type: Some("wayland".into()),
                wayland_display_set: true,
                wayland_socket_inherited: false,
                wayland_named_socket_present: true,
                x11_display_set: false,
            },
            portal: LinuxPortalProbe {
                session_bus_available: true,
                portal_service_running: true,
                portal_service_activatable: true,
                screencast: PortalScreenCastProbe {
                    present: true,
                    version: Some(4),
                    supports_monitor_source: Some(true),
                    supports_window_source: Some(true),
                },
                remote_desktop: PortalRemoteDesktopProbe {
                    present: true,
                    version: Some(2),
                    supports_eis: true,
                    supports_pointer_and_keyboard: Some(true),
                },
                libei_socket_reachable: false,
            },
            pipewire: LinuxPipeWireProbe { socket_present: true, socket_accessible: true },
            x11: LinuxX11Probe::default(),
            ydotool: LinuxYdotoolProbe::default(),
            perfuncted: LinuxPerfunctedProbe::default(),
            audio: LinuxAudioProbe { accessible_input_nodes: 1, accessible_output_nodes: 1 },
        };

        assert!(linux.portal.is_eis_ready());
        let discovery = authoritative_discovery(DisplayCoordinateSpace::Logical);
        let readiness = evaluate_platform_readiness(
            DisplayServer::Wayland,
            InputBackendKind::LinuxWaylandPortal,
            &discovery,
            &sample_audio_both(),
            Some(&linux),
        );
        assert_eq!(readiness.capture.status, ReadinessStatus::Ready);
        assert!(readiness.capture.remediation.is_empty());
        assert_eq!(readiness.input.status, ReadinessStatus::Ready);
        assert!(readiness.input.remediation.is_empty());
        assert_eq!(readiness.audio.status, ReadinessStatus::Ready);
        assert!(readiness.audio.remediation.is_empty());

        let fractional = crate::display::gnome_fractional_discovery();
        let backend =
            crate::input::select_input_backend(DisplayServer::Wayland, false, linux.portal.is_eis_ready(), true, true);
        assert_eq!(backend, InputBackendKind::LinuxWaylandPortal);
        let scaled = evaluate_platform_readiness(
            DisplayServer::Wayland,
            backend,
            &fractional,
            &sample_audio_both(),
            Some(&linux),
        );
        assert_eq!(scaled, readiness);
        assert_eq!(
            evaluate_input_readiness(DisplayServer::Wayland, InputBackendKind::LinuxYdotool, &fractional, Some(&linux))
                .status,
            ReadinessStatus::Unavailable
        );

        // Kernel PCM inventory without accessible /dev/snd nodes (e.g. container) must degrade audio.
        let mut container_audio = linux.clone();
        container_audio.audio = LinuxAudioProbe::default();
        let container_readiness = evaluate_platform_readiness(
            DisplayServer::Wayland,
            InputBackendKind::LinuxWaylandPortal,
            &discovery,
            &sample_audio_both(),
            Some(&container_audio),
        );
        assert_eq!(container_readiness.audio.status, ReadinessStatus::Degraded);
        assert!(container_readiness.audio.summary.contains("/dev/snd"));

        // Missing public PipeWire socket degrades rather than hard-fails capture when ScreenCast portal is ready.
        let mut no_public_pw = linux.clone();
        no_public_pw.pipewire = LinuxPipeWireProbe::default();
        let pw_degraded = evaluate_platform_readiness(
            DisplayServer::Wayland,
            InputBackendKind::LinuxWaylandPortal,
            &discovery,
            &sample_audio_both(),
            Some(&no_public_pw),
        );
        assert_eq!(pw_degraded.capture.status, ReadinessStatus::Degraded);
        assert!(pw_degraded.capture.summary.contains("OpenPipeWireRemote"));

        // Inventory-only Wayland-to-X11 fallback discovery must be marked unavailable for both capture and input.
        let x11_fallback = inventory_only_discovery(DisplayCoordinateSpace::Physical);
        let fallback_readiness = evaluate_platform_readiness(
            DisplayServer::Wayland,
            InputBackendKind::LinuxWaylandPortal,
            &x11_fallback,
            &sample_audio_both(),
            Some(&linux),
        );
        assert_eq!(fallback_readiness.capture.status, ReadinessStatus::Unavailable);
        assert!(fallback_readiness.capture.summary.contains("fell back to X11"));
        assert_eq!(fallback_readiness.input.status, ReadinessStatus::Unavailable);
        assert!(fallback_readiness.input.summary.contains("not authoritative"));
    }

    #[test]
    fn wayland_activatable_idle_portal_reports_degraded_for_capture_and_input() {
        let linux = LinuxCapabilities {
            session: LinuxSessionProbe {
                xdg_session_type: Some("wayland".into()),
                wayland_display_set: true,
                wayland_socket_inherited: false,
                wayland_named_socket_present: true,
                x11_display_set: false,
            },
            portal: LinuxPortalProbe {
                session_bus_available: true,
                portal_service_running: false,
                portal_service_activatable: true,
                ..LinuxPortalProbe::default()
            },
            pipewire: LinuxPipeWireProbe { socket_present: true, socket_accessible: true },
            x11: LinuxX11Probe::default(),
            ydotool: LinuxYdotoolProbe {
                binary_found: true,
                socket_present: true,
                socket_reachable: true,
                cli_compatible: Some(true),
                uinput: LinuxUinputProbe { exists: true, readable: true, writable: true },
            },
            perfuncted: LinuxPerfunctedProbe::default(),
            audio: LinuxAudioProbe { accessible_input_nodes: 1, accessible_output_nodes: 1 },
        };

        assert!(linux.ydotool.is_ready());
        let discovery = authoritative_discovery(DisplayCoordinateSpace::Logical);
        let with_ydotool = evaluate_platform_readiness(
            DisplayServer::Wayland,
            InputBackendKind::LinuxYdotool,
            &discovery,
            &sample_audio_both(),
            Some(&linux),
        );
        assert_eq!(with_ydotool.capture.status, ReadinessStatus::Degraded);
        assert!(
            with_ydotool.capture.remediation.iter().any(|h| h.contains("systemctl --user start xdg-desktop-portal"))
        );
        assert_eq!(with_ydotool.input.status, ReadinessStatus::Degraded);
        assert!(with_ydotool.input.summary.contains("activatable and idle"));

        let without_ydotool = evaluate_platform_readiness(
            DisplayServer::Wayland,
            InputBackendKind::Unavailable,
            &discovery,
            &sample_audio_both(),
            Some(&LinuxCapabilities { ydotool: LinuxYdotoolProbe::default(), ..linux.clone() }),
        );
        assert_eq!(without_ydotool.input.status, ReadinessStatus::Degraded);
        assert!(without_ydotool.input.summary.contains("pending portal activation"));

        // Scaled primary display at non-zero origin must degrade ydotool input readiness.
        let mut scaled_origin = DisplayDiscovery::with_authority(
            vec![DisplayInfo {
                id: 2,
                name: "DP-2".into(),
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
                scale_factor: 1.5,
                is_primary: true,
            }],
            DisplayCoordinateSpace::Logical,
            true,
        );
        let ydotool_only = LinuxCapabilities { portal: LinuxPortalProbe::default(), ..linux };
        let scaled_readiness = evaluate_platform_readiness(
            DisplayServer::Wayland,
            InputBackendKind::LinuxYdotool,
            &scaled_origin,
            &sample_audio_both(),
            Some(&ydotool_only),
        );
        assert_eq!(scaled_readiness.input.status, ReadinessStatus::Degraded);
        assert!(scaled_readiness.input.summary.contains("non-zero origin"));
        scaled_origin.displays[0].x = 0;
        let origin_readiness = evaluate_platform_readiness(
            DisplayServer::Wayland,
            InputBackendKind::LinuxYdotool,
            &scaled_origin,
            &sample_audio_both(),
            Some(&ydotool_only),
        );
        assert_eq!(origin_readiness.input.status, ReadinessStatus::Ready);
    }

    #[test]
    fn wayland_unavailable_emits_portal_and_uinput_remediation_hints() {
        let linux = LinuxCapabilities {
            session: LinuxSessionProbe {
                xdg_session_type: Some("wayland".into()),
                wayland_display_set: true,
                wayland_socket_inherited: false,
                wayland_named_socket_present: true,
                x11_display_set: false,
            },
            portal: LinuxPortalProbe {
                session_bus_available: true,
                portal_service_running: true,
                portal_service_activatable: true,
                screencast: PortalScreenCastProbe::default(),
                remote_desktop: PortalRemoteDesktopProbe::default(),
                libei_socket_reachable: false,
            },
            pipewire: LinuxPipeWireProbe::default(),
            x11: LinuxX11Probe::default(),
            ydotool: LinuxYdotoolProbe {
                binary_found: true,
                socket_present: false,
                socket_reachable: false,
                cli_compatible: None,
                uinput: LinuxUinputProbe { exists: true, readable: false, writable: false },
            },
            perfuncted: LinuxPerfunctedProbe::default(),
            audio: LinuxAudioProbe::default(),
        };

        let discovery = authoritative_discovery(DisplayCoordinateSpace::Logical);
        let readiness = evaluate_platform_readiness(
            DisplayServer::Wayland,
            InputBackendKind::Unavailable,
            &discovery,
            &[],
            Some(&linux),
        );
        assert_eq!(readiness.capture.status, ReadinessStatus::Unavailable);
        assert!(readiness.capture.remediation.iter().any(|h| h.contains("xdg-desktop-portal")));
        assert!(readiness.capture.remediation.iter().any(|h| h.contains("pipewire")));

        assert_eq!(readiness.input.status, ReadinessStatus::Unavailable);
        assert!(readiness.input.remediation.iter().any(|h| h.contains("/dev/uinput") && h.contains("ydotoold")));
        assert!(readiness.input.remediation.iter().any(|h| h.contains("--dry-run")));

        assert_eq!(readiness.audio.status, ReadinessStatus::Unavailable);
        assert!(readiness.audio.remediation.iter().any(|h| h.contains("pipewire-pulse")));
    }

    #[test]
    fn x11_readiness_checks_xtest_mit_shm_authority_and_never_suggests_xauth_list() {
        let linux_ready = LinuxCapabilities {
            session: LinuxSessionProbe {
                xdg_session_type: Some("x11".into()),
                wayland_display_set: false,
                wayland_socket_inherited: false,
                wayland_named_socket_present: false,
                x11_display_set: true,
            },
            x11: LinuxX11Probe {
                display_set: true,
                server_reachable: true,
                xtest_available: true,
                mit_shm_available: false,
            },
            ..LinuxCapabilities::default()
        };

        let auth_discovery = authoritative_discovery(DisplayCoordinateSpace::Physical);
        let readiness = evaluate_platform_readiness(
            DisplayServer::X11,
            InputBackendKind::Enigo,
            &auth_discovery,
            &sample_audio_both(),
            Some(&linux_ready),
        );
        assert_eq!(readiness.capture.status, ReadinessStatus::Ready);
        assert!(readiness.capture.summary.contains("GetImage fallback"));
        assert_eq!(readiness.input.status, ReadinessStatus::Ready);

        // Inventory-only X11 root fallback must be unavailable for both capture and input.
        let non_auth_discovery = inventory_only_discovery(DisplayCoordinateSpace::Physical);
        let non_auth = evaluate_platform_readiness(
            DisplayServer::X11,
            InputBackendKind::Enigo,
            &non_auth_discovery,
            &sample_audio_both(),
            Some(&linux_ready),
        );
        assert_eq!(non_auth.capture.status, ReadinessStatus::Unavailable);
        assert!(non_auth.capture.summary.contains("not authoritative"));
        assert_eq!(non_auth.input.status, ReadinessStatus::Unavailable);
        assert!(non_auth.input.summary.contains("not authoritative"));

        // Unreachable X11 must never tell the user to run `xauth list`.
        let unreachable = LinuxCapabilities {
            x11: LinuxX11Probe {
                display_set: true,
                server_reachable: false,
                xtest_available: false,
                mit_shm_available: false,
            },
            ..linux_ready.clone()
        };
        let unreachable_readiness = evaluate_platform_readiness(
            DisplayServer::X11,
            InputBackendKind::Enigo,
            &empty_discovery(DisplayCoordinateSpace::Physical),
            &sample_audio_both(),
            Some(&unreachable),
        );
        for hint in unreachable_readiness.capture.remediation.iter().chain(&unreachable_readiness.input.remediation) {
            assert!(!hint.contains("xauth list"), "remediation must never dump Xauthority cookies: {hint}");
        }
        assert!(unreachable_readiness.capture.remediation.iter().any(|h| h.contains("xdpyinfo >/dev/null")));

        let linux_no_xtest = LinuxCapabilities {
            x11: LinuxX11Probe {
                display_set: true,
                server_reachable: true,
                xtest_available: false,
                mit_shm_available: true,
            },
            ..linux_ready
        };
        let no_xtest = evaluate_platform_readiness(
            DisplayServer::X11,
            InputBackendKind::Enigo,
            &auth_discovery,
            &sample_audio_both(),
            Some(&linux_no_xtest),
        );
        assert_eq!(no_xtest.capture.status, ReadinessStatus::Ready);
        assert!(no_xtest.capture.summary.contains("MIT-SHM"));
        assert_eq!(no_xtest.input.status, ReadinessStatus::Unavailable);
        assert!(no_xtest.input.remediation.iter().any(|h| h.contains("XTEST")));
    }

    #[test]
    fn headless_readiness_is_unavailable_with_dry_run_and_no_video_hints() {
        let linux = LinuxCapabilities::default();
        let readiness = evaluate_platform_readiness(
            DisplayServer::Headless,
            InputBackendKind::DryRun,
            &empty_discovery(DisplayCoordinateSpace::Logical),
            &[],
            Some(&linux),
        );
        assert_eq!(readiness.capture.status, ReadinessStatus::Unavailable);
        assert!(readiness.capture.remediation.iter().any(|h| h.contains("--no-video")));
        assert_eq!(readiness.input.status, ReadinessStatus::Unavailable);
        assert!(readiness.input.remediation.iter().any(|h| h.contains("--dry-run")));
        assert_eq!(readiness.audio.status, ReadinessStatus::Unavailable);
    }

    #[test]
    fn perfuncted_readiness_validates_prerequisites_and_marks_unverified_version_degraded() {
        let bad_linux = LinuxCapabilities {
            session: LinuxSessionProbe {
                xdg_session_type: Some("wayland".into()),
                wayland_display_set: true,
                wayland_socket_inherited: true,
                wayland_named_socket_present: false,
                x11_display_set: false,
            },
            ydotool: LinuxYdotoolProbe {
                uinput: LinuxUinputProbe { exists: true, readable: true, writable: true },
                ..LinuxYdotoolProbe::default()
            },
            perfuncted: LinuxPerfunctedProbe { selected: true, binary_found: false },
            ..LinuxCapabilities::default()
        };
        let discovery = authoritative_discovery(DisplayCoordinateSpace::Logical);
        let bad = evaluate_platform_readiness(
            DisplayServer::Wayland,
            InputBackendKind::LinuxPerfuncted,
            &discovery,
            &sample_audio_both(),
            Some(&bad_linux),
        );
        assert_eq!(bad.input.status, ReadinessStatus::Unavailable);
        assert!(bad.input.summary.contains("/dev/uinput"));
        assert!(bad.input.summary.contains("`pf`"));
        assert!(bad.input.summary.contains("WAYLAND_SOCKET"));

        let good_linux = LinuxCapabilities {
            session: LinuxSessionProbe {
                xdg_session_type: Some("wayland".into()),
                wayland_display_set: true,
                wayland_socket_inherited: false,
                wayland_named_socket_present: true,
                x11_display_set: false,
            },
            ydotool: LinuxYdotoolProbe {
                uinput: LinuxUinputProbe { exists: true, readable: false, writable: false },
                ..LinuxYdotoolProbe::default()
            },
            perfuncted: LinuxPerfunctedProbe { selected: true, binary_found: true },
            ..LinuxCapabilities::default()
        };
        let good = evaluate_platform_readiness(
            DisplayServer::Wayland,
            InputBackendKind::LinuxPerfuncted,
            &discovery,
            &sample_audio_both(),
            Some(&good_linux),
        );
        assert_eq!(good.input.status, ReadinessStatus::Degraded);
        assert!(good.input.summary.contains("remain unverified"));
        assert!(good.input.remediation.iter().any(|h| h.contains("pf version")));
        assert!(!good.input.remediation.iter().any(|h| h.contains("exec --dry-run")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn probe_pipewire_checks_socket_metadata_without_connecting() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!(
            "opendyv-pw-probe-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("pipewire-0");

        // Missing socket
        let missing = live::probe_pipewire_from(None, None, Some(dir.as_os_str()));
        assert_eq!(missing, LinuxPipeWireProbe { socket_present: false, socket_accessible: false });

        // Present socket: verify probe does NOT trigger a connection on the listener.
        let listener = UnixListener::bind(&sock_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let present = live::probe_pipewire_from(None, None, Some(dir.as_os_str()));
        assert_eq!(present, LinuxPipeWireProbe { socket_present: true, socket_accessible: true });
        assert!(
            matches!(listener.accept(), Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "PipeWire probe must never connect to a socket-activated listener"
        );

        // Inaccessible socket (non-root)
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let denied = live::probe_pipewire_from(None, None, Some(dir.as_os_str()));
        assert!(denied.socket_present);
        // SAFETY: `geteuid` has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            assert!(!denied.socket_accessible);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn probe_uinput_at_reports_existence_and_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "opendyv-uinput-probe-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let missing_path = dir.join("missing");
        assert_eq!(live::probe_uinput_at(&missing_path), LinuxUinputProbe::default());

        let rw_path = dir.join("uinput-rw");
        std::fs::write(&rw_path, b"").unwrap();
        std::fs::set_permissions(&rw_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let rw = live::probe_uinput_at(&rw_path);
        assert!(rw.exists);
        assert!(rw.readable);
        assert!(rw.writable);

        let ro_path = dir.join("uinput-ro");
        std::fs::write(&ro_path, b"").unwrap();
        std::fs::set_permissions(&ro_path, std::fs::Permissions::from_mode(0o400)).unwrap();
        let ro = live::probe_uinput_at(&ro_path);
        assert!(ro.exists);
        assert!(ro.readable);
        // SAFETY: `geteuid` has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            assert!(!ro.writable);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn probe_portal_on_connection_decodes_running_and_idle_activatable_portals_without_activating() {
        use std::collections::HashMap;
        use std::io::{BufRead, BufReader, Read, Write};
        use std::os::unix::net::UnixStream;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        use ashpd::zbus;
        use ashpd::zbus::message::{Message, PrimaryHeader};

        fn spawn_mock_dbus_server(
            server_sock: UnixStream,
            portal_owner: Option<String>,
            activatable: Vec<String>,
            start_calls: Arc<AtomicUsize>,
            get_all_calls: Arc<AtomicUsize>,
            stop: Arc<std::sync::atomic::AtomicBool>,
        ) -> std::thread::JoinHandle<()> {
            std::thread::spawn(move || {
                let _ = server_sock.set_read_timeout(Some(Duration::from_millis(50)));
                let _ = server_sock.set_write_timeout(Some(Duration::from_secs(5)));
                let mut writer = server_sock.try_clone().unwrap();
                let mut reader = BufReader::new(server_sock);

                // Minimal D-Bus SASL handshake (`\0`, AUTH EXTERNAL -> OK, NEGOTIATE_UNIX_FD -> AGREE, BEGIN).
                let mut nul = [0u8; 1];
                loop {
                    match reader.read_exact(&mut nul) {
                        Ok(()) => break,
                        Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                            if stop.load(Ordering::Relaxed) {
                                return;
                            }
                        }
                        Err(_) => return,
                    }
                }
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) => return,
                        Ok(_) => {}
                        Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                            if stop.load(Ordering::Relaxed) {
                                return;
                            }
                            continue;
                        }
                        Err(_) => return,
                    }
                    let cmd = line.trim();
                    if cmd.starts_with("AUTH") {
                        writer.write_all(b"OK 0123456789abcdef0123456789abcdef\r\n").unwrap();
                    } else if cmd == "NEGOTIATE_UNIX_FD" {
                        writer.write_all(b"AGREE_UNIX_FD\r\n").unwrap();
                    } else if cmd == "BEGIN" {
                        break;
                    }
                }

                // Serve D-Bus method calls until the client disconnects or the test finishes.
                loop {
                    let mut prefix = [0u8; 16];
                    match reader.read_exact(&mut prefix) {
                        Ok(()) => {}
                        Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                            if stop.load(Ordering::Relaxed) {
                                break;
                            }
                            continue;
                        }
                        Err(_) => break,
                    }
                    let (_, total_len) = PrimaryHeader::parse_with_len(&prefix).unwrap();
                    let mut buf = vec![0u8; total_len];
                    buf[..16].copy_from_slice(&prefix);
                    if reader.read_exact(&mut buf[16..]).is_err() {
                        break;
                    }
                    let mut fds = Vec::new();
                    let msg = Message::from_parts(buf, &mut fds).unwrap();
                    let hdr = msg.header();
                    let member = hdr.member().map(|m| m.as_str()).unwrap_or_default();

                    let reply = match member {
                        "Hello" => {
                            Message::method_return(&hdr).sender("org.freedesktop.DBus").build(&":1.100").unwrap()
                        }
                        "ListActivatableNames" => {
                            Message::method_return(&hdr).sender("org.freedesktop.DBus").build(&activatable).unwrap()
                        }
                        "GetNameOwner" => {
                            let requested: String = msg.body().deserialize().unwrap();
                            if requested == "org.freedesktop.portal.Desktop"
                                && let Some(ref owner) = portal_owner
                            {
                                Message::method_return(&hdr).sender("org.freedesktop.DBus").build(owner).unwrap()
                            } else {
                                Message::error(&hdr, "org.freedesktop.DBus.Error.NameHasNoOwner")
                                    .sender("org.freedesktop.DBus")
                                    .build(&"name has no owner")
                                    .unwrap()
                            }
                        }
                        "StartServiceByName" => {
                            start_calls.fetch_add(1, Ordering::Relaxed);
                            Message::method_return(&hdr).sender("org.freedesktop.DBus").build(&1u32).unwrap()
                        }
                        "GetAll" => {
                            get_all_calls.fetch_add(1, Ordering::Relaxed);
                            let iface: String = msg.body().deserialize().unwrap();
                            let mut props: HashMap<&str, zbus::Variant<'_>> = HashMap::new();
                            if iface == "org.freedesktop.portal.ScreenCast" {
                                props.insert("version", zbus::Variant::from(4u32));
                                props.insert("AvailableSourceTypes", zbus::Variant::from(1u32));
                            } else if iface == "org.freedesktop.portal.RemoteDesktop" {
                                props.insert("version", zbus::Variant::from(2u32));
                                props.insert("AvailableDeviceTypes", zbus::Variant::from(3u32));
                            }
                            Message::method_return(&hdr)
                                .sender(portal_owner.as_deref().unwrap_or(":1.42"))
                                .build(&props)
                                .unwrap()
                        }
                        _ => Message::error(&hdr, "org.freedesktop.DBus.Error.UnknownMethod")
                            .sender("org.freedesktop.DBus")
                            .build(&"unknown method")
                            .unwrap(),
                    };

                    if writer.write_all(reply.data()).is_err() {
                        break;
                    }
                }
            })
        }

        // Case 1: Running portal exposing ScreenCast v4 (monitor) + RemoteDesktop v2 (pointer+keyboard).
        {
            let (client_sock, server_sock) = UnixStream::pair().unwrap();
            let start_calls = Arc::new(AtomicUsize::new(0));
            let get_all_calls = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let server = spawn_mock_dbus_server(
                server_sock,
                Some(":1.42".into()),
                vec!["org.freedesktop.portal.Desktop".into()],
                Arc::clone(&start_calls),
                Arc::clone(&get_all_calls),
                Arc::clone(&stop),
            );

            let client_conn = tokio::time::timeout(
                Duration::from_secs(5),
                zbus::connection::Builder::unix_stream(client_sock).build(),
            )
            .await
            .unwrap()
            .unwrap();
            let probed =
                tokio::time::timeout(Duration::from_secs(5), live::probe_portal_on_connection(&client_conn, false))
                    .await
                    .unwrap();
            stop.store(true, Ordering::Relaxed);
            client_conn.graceful_shutdown().await;
            server.join().unwrap();

            assert!(probed.session_bus_available);
            assert!(probed.portal_service_running);
            assert!(probed.portal_service_activatable);
            assert_eq!(
                probed.screencast,
                PortalScreenCastProbe {
                    present: true,
                    version: Some(4),
                    supports_monitor_source: Some(true),
                    supports_window_source: Some(false),
                }
            );
            assert_eq!(
                probed.remote_desktop,
                PortalRemoteDesktopProbe {
                    present: true,
                    version: Some(2),
                    supports_eis: true,
                    supports_pointer_and_keyboard: Some(true),
                }
            );
            assert!(probed.is_eis_ready());
            assert_eq!(start_calls.load(Ordering::Relaxed), 0);
            assert_eq!(get_all_calls.load(Ordering::Relaxed), 2);
        }

        // Case 2: Idle activatable portal — doctor must NOT activate it or call GetAll on portal interfaces.
        {
            let (client_sock, server_sock) = UnixStream::pair().unwrap();
            let start_calls = Arc::new(AtomicUsize::new(0));
            let get_all_calls = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let server = spawn_mock_dbus_server(
                server_sock,
                None,
                vec!["org.freedesktop.portal.Desktop".into()],
                Arc::clone(&start_calls),
                Arc::clone(&get_all_calls),
                Arc::clone(&stop),
            );

            let client_conn = tokio::time::timeout(
                Duration::from_secs(5),
                zbus::connection::Builder::unix_stream(client_sock).build(),
            )
            .await
            .unwrap()
            .unwrap();
            let probed =
                tokio::time::timeout(Duration::from_secs(5), live::probe_portal_on_connection(&client_conn, false))
                    .await
                    .unwrap();
            stop.store(true, Ordering::Relaxed);
            client_conn.graceful_shutdown().await;
            server.join().unwrap();

            assert!(probed.session_bus_available);
            assert!(!probed.portal_service_running);
            assert!(probed.portal_service_activatable);
            assert!(probed.is_activatable_idle());
            assert!(!probed.screencast.present);
            assert!(!probed.remote_desktop.present);
            assert_eq!(start_calls.load(Ordering::Relaxed), 0);
            assert_eq!(get_all_calls.load(Ordering::Relaxed), 0);
        }
    }

    #[cfg(all(target_os = "linux", target_endian = "little"))]
    #[test]
    fn probe_x11_extensions_queries_xtest_and_mit_shm_over_mock_x11_stream() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        use std::time::{Duration, Instant};

        use x11rb::rust_connection::{DefaultStream, RustConnection};

        use crate::display::x11::{DeadlineStream, SharedDeadline};

        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();

        let server = std::thread::spawn(move || {
            let mut setup_hdr = [0u8; 12];
            server_stream.read_exact(&mut setup_hdr).unwrap();
            assert_eq!(setup_hdr[0], b'l');
            let auth_name_len = u16::from_le_bytes([setup_hdr[6], setup_hdr[7]]) as usize;
            let auth_data_len = u16::from_le_bytes([setup_hdr[8], setup_hdr[9]]) as usize;
            let padded_auth = ((auth_name_len + 3) & !3) + ((auth_data_len + 3) & !3);
            if padded_auth > 0 {
                let mut discard = vec![0u8; padded_auth];
                server_stream.read_exact(&mut discard).unwrap();
            }

            let mut reply = vec![0u8; 8 + 72];
            reply[0] = 1;
            reply[2..4].copy_from_slice(&11u16.to_le_bytes());
            reply[6..8].copy_from_slice(&18u16.to_le_bytes());
            reply[12..16].copy_from_slice(&0x0020_0000u32.to_le_bytes());
            reply[16..20].copy_from_slice(&0x001f_ffffu32.to_le_bytes());
            reply[26..28].copy_from_slice(&65535u16.to_le_bytes());
            reply[28] = 1;
            reply[29] = 0;
            reply[32] = 32;
            reply[33] = 32;
            reply[34] = 8;
            reply[35] = 255;
            server_stream.write_all(&reply).unwrap();

            for seq in 1u16..=2 {
                let mut req_hdr = [0u8; 8];
                server_stream.read_exact(&mut req_hdr).unwrap();
                assert_eq!(req_hdr[0], 98);
                let total_len = (u16::from_le_bytes([req_hdr[2], req_hdr[3]]) as usize) * 4;
                let name_len = u16::from_le_bytes([req_hdr[4], req_hdr[5]]) as usize;
                let mut body = vec![0u8; total_len - 8];
                server_stream.read_exact(&mut body).unwrap();
                let name = &body[..name_len];

                let present = u8::from(name == b"XTEST");
                let mut ext_reply = [0u8; 32];
                ext_reply[0] = 1;
                ext_reply[2..4].copy_from_slice(&seq.to_le_bytes());
                ext_reply[8] = present;
                ext_reply[9] = if present == 1 { 132 } else { 0 };
                server_stream.write_all(&ext_reply).unwrap();
            }
        });

        let (inner, _) = DefaultStream::from_unix_stream(client_stream).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let conn = RustConnection::connect_to_stream_with_auth_info(
            DeadlineStream::new(inner, SharedDeadline::new(deadline)),
            0,
            Vec::new(),
            Vec::new(),
        )
        .unwrap();

        let (xtest, mit_shm) = live::probe_x11_extensions_on_connection(&conn);
        assert!(xtest);
        assert!(!mit_shm);
        server.join().unwrap();
    }

    #[test]
    fn portal_window_lens_requires_wayland_and_usable_screencast_portal() {
        let running_with_window = LinuxPortalProbe {
            session_bus_available: true,
            portal_service_running: true,
            portal_service_activatable: true,
            screencast: PortalScreenCastProbe {
                present: true,
                version: Some(4),
                supports_monitor_source: Some(true),
                supports_window_source: Some(true),
            },
            ..LinuxPortalProbe::default()
        };
        assert!(portal_window_lens_available(DisplayServer::Wayland, &running_with_window));
        assert!(!portal_window_lens_available(DisplayServer::X11, &running_with_window));

        let monitor_only = LinuxPortalProbe {
            screencast: PortalScreenCastProbe {
                present: true,
                version: Some(4),
                supports_monitor_source: Some(true),
                supports_window_source: Some(false),
            },
            ..running_with_window.clone()
        };
        assert!(!portal_window_lens_available(DisplayServer::Wayland, &monitor_only));

        let unreported_sources = LinuxPortalProbe {
            screencast: PortalScreenCastProbe {
                present: true,
                version: Some(4),
                supports_monitor_source: None,
                supports_window_source: None,
            },
            ..running_with_window.clone()
        };
        assert!(!portal_window_lens_available(DisplayServer::Wayland, &unreported_sources));

        let activatable_idle = LinuxPortalProbe {
            session_bus_available: true,
            portal_service_running: false,
            portal_service_activatable: true,
            ..LinuxPortalProbe::default()
        };
        assert!(!portal_window_lens_available(DisplayServer::Wayland, &activatable_idle));

        let no_bus = LinuxPortalProbe { session_bus_available: false, ..running_with_window.clone() };
        assert!(!portal_window_lens_available(DisplayServer::Wayland, &no_bus));

        let running_no_screencast =
            LinuxPortalProbe { screencast: PortalScreenCastProbe::default(), ..running_with_window };
        assert!(!portal_window_lens_available(DisplayServer::Wayland, &running_no_screencast));

        let unavailable = LinuxPortalProbe {
            session_bus_available: true,
            portal_service_running: false,
            portal_service_activatable: false,
            ..LinuxPortalProbe::default()
        };
        assert!(!portal_window_lens_available(DisplayServer::Wayland, &unavailable));
    }
}
