//! Non-mutating Linux runtime capability probes and cross-platform readiness evaluation for `opendyv doctor`.
//!
//! Probes inspect session environment variables, XDG Desktop Portal D-Bus interfaces (`ScreenCast`,
//! `RemoteDesktop`), PipeWire sockets, X11 extensions (`XTEST`, `MIT-SHM`), `ydotoold` sockets, and
//! `/dev/uinput` permissions using short bounded timeouts and read-only checks. No probe opens a
//! desktop consent dialog, activates a D-Bus daemon, injects input, or opens `/dev/uinput`.

use std::ffi::OsStr;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::DisplayServer;
use crate::audio::AudioDeviceSummary;
use crate::display::DisplayInfo;
use crate::input::InputBackendKind;

const SOURCE_TYPE_MONITOR: u32 = 1;
const DEVICE_TYPE_KEYBOARD: u32 = 1;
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinuxSessionProbe {
    pub xdg_session_type: Option<String>,
    pub wayland_display_set: bool,
    pub x11_display_set: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortalScreenCastProbe {
    pub present: bool,
    pub version: Option<u32>,
    pub supports_monitor_source: Option<bool>,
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
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinuxPipeWireProbe {
    pub socket_present: bool,
    pub socket_reachable: bool,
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
pub struct LinuxCapabilities {
    pub session: LinuxSessionProbe,
    pub portal: LinuxPortalProbe,
    pub pipewire: LinuxPipeWireProbe,
    pub x11: LinuxX11Probe,
    pub ydotool: LinuxYdotoolProbe,
    pub perfuncted: LinuxPerfunctedProbe,
}

/// Sanitizes `$XDG_SESSION_TYPE` for diagnostic output, keeping only lowercase ASCII identifier
/// characters (`a-z`, `0-9`, `-`, `_`, `.`) up to 32 bytes so control characters never reach logs or JSON.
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
    }
}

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

/// Evaluates structured capture, input, and audio readiness from collected diagnostics and optional
/// Linux runtime capability probes.
pub fn evaluate_platform_readiness(
    display_server: DisplayServer,
    input_backend: InputBackendKind,
    displays: &[DisplayInfo],
    audio_devices: &[AudioDeviceSummary],
    linux: Option<&LinuxCapabilities>,
) -> PlatformReadiness {
    let capture = evaluate_capture_readiness(display_server, displays, linux);
    let input = evaluate_input_readiness(display_server, input_backend, linux);
    let audio = evaluate_audio_readiness(audio_devices, linux.is_some());
    PlatformReadiness { capture, input, audio }
}

fn evaluate_capture_readiness(
    display_server: DisplayServer,
    displays: &[DisplayInfo],
    linux: Option<&LinuxCapabilities>,
) -> ReadinessCheck {
    match display_server {
        DisplayServer::Wayland => {
            let Some(linux) = linux else {
                return ReadinessCheck {
                    status: ReadinessStatus::Unavailable,
                    summary: "Wayland capture probes unavailable".into(),
                    remediation: vec!["Run without video if needed: opendyv run --no-video".into()],
                };
            };

            let mut issues = Vec::new();
            let mut remediation = Vec::new();
            let mut portal_only_activatable = false;

            if !linux.portal.session_bus_available {
                issues.push("D-Bus session bus unavailable");
                push_unique(
                    &mut remediation,
                    "Ensure a D-Bus user session bus is running: echo \"${DBUS_SESSION_BUS_ADDRESS:-$XDG_RUNTIME_DIR/bus}\"",
                );
            } else if !linux.portal.portal_service_running {
                if linux.portal.portal_service_activatable {
                    portal_only_activatable = true;
                    issues.push("XDG Desktop Portal is activatable but not currently running");
                    push_unique(&mut remediation, "systemctl --user start xdg-desktop-portal");
                } else {
                    issues.push("org.freedesktop.portal.Desktop service not found on session bus");
                    push_unique(
                        &mut remediation,
                        "Install xdg-desktop-portal and a compositor backend (xdg-desktop-portal-gnome, xdg-desktop-portal-kde, or xdg-desktop-portal-wlr), then run: systemctl --user restart xdg-desktop-portal",
                    );
                }
            } else if !linux.portal.screencast.present {
                issues.push("XDG Desktop Portal ScreenCast interface not present");
                push_unique(
                    &mut remediation,
                    "Install a ScreenCast portal backend (xdg-desktop-portal-gnome, xdg-desktop-portal-kde, or xdg-desktop-portal-wlr), then run: systemctl --user restart xdg-desktop-portal",
                );
            } else if linux.portal.screencast.supports_monitor_source == Some(false) {
                issues.push("ScreenCast portal does not advertise monitor capture support");
                push_unique(
                    &mut remediation,
                    "Enable monitor sharing in your XDG Desktop Portal backend, or run: opendyv run --no-video",
                );
            }

            if !linux.pipewire.socket_reachable {
                if linux.pipewire.socket_present {
                    issues.push("PipeWire socket exists but is not accepting connections");
                    push_unique(&mut remediation, "systemctl --user restart pipewire wireplumber");
                } else {
                    issues.push("PipeWire socket not found");
                    push_unique(&mut remediation, "systemctl --user enable --now pipewire wireplumber");
                }
            }

            if displays.is_empty() {
                issues.push("no Wayland outputs enumerated");
                push_unique(
                    &mut remediation,
                    "Verify Wayland outputs are active (echo \"$WAYLAND_DISPLAY\"), or run: opendyv run --no-video",
                );
            }

            if issues.is_empty() {
                let version_note = linux.portal.screencast.version.map(|v| format!(" v{v}")).unwrap_or_default();
                return ReadinessCheck {
                    status: ReadinessStatus::Ready,
                    summary: format!(
                        "Wayland ScreenCast{version_note} + PipeWire socket ready ({} display(s))",
                        displays.len()
                    ),
                    remediation,
                };
            }

            let pipewire_and_displays_ok = linux.pipewire.socket_reachable && !displays.is_empty();
            let portal_and_pipewire_ok = linux.portal.screencast.present
                && linux.portal.screencast.supports_monitor_source != Some(false)
                && linux.pipewire.socket_reachable;
            let status = if (portal_only_activatable && pipewire_and_displays_ok)
                || (portal_and_pipewire_ok && displays.is_empty())
            {
                ReadinessStatus::Degraded
            } else {
                ReadinessStatus::Unavailable
            };

            ReadinessCheck { status, summary: format!("Wayland capture not ready: {}", issues.join("; ")), remediation }
        }
        DisplayServer::X11 => {
            if let Some(linux) = linux {
                if !linux.x11.server_reachable {
                    return ReadinessCheck {
                        status: ReadinessStatus::Unavailable,
                        summary: "X11 server unreachable on $DISPLAY".into(),
                        remediation: vec![
                            "Verify your X11 display and Xauthority: echo \"$DISPLAY\" && xauth list".into(),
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
                    summary: format!("Windows DXGI capture ready ({} display(s))", displays.len()),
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

fn evaluate_perfuncted_readiness(display_server: DisplayServer, linux: &LinuxCapabilities) -> ReadinessCheck {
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
    if issues.is_empty() {
        ReadinessCheck {
            status: ReadinessStatus::Ready,
            summary: format!("Perfuncted (`pf`) input backend ready on {display_server:?}"),
            remediation,
        }
    } else {
        ReadinessCheck {
            status: ReadinessStatus::Unavailable,
            summary: format!("Perfuncted input backend not ready: {}", issues.join("; ")),
            remediation,
        }
    }
}

fn evaluate_input_readiness(
    display_server: DisplayServer,
    input_backend: InputBackendKind,
    linux: Option<&LinuxCapabilities>,
) -> ReadinessCheck {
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
                return evaluate_perfuncted_readiness(display_server, linux);
            }

            match input_backend {
                InputBackendKind::LinuxWaylandPortal => {
                    let detail = if linux.portal.libei_socket_reachable {
                        "Wayland EIS input ready via $LIBEI_SOCKET".to_string()
                    } else {
                        let ver = linux.portal.remote_desktop.version.map(|v| format!(" v{v}")).unwrap_or_default();
                        format!("Wayland RemoteDesktop{ver} portal + EIS ready")
                    };
                    ReadinessCheck { status: ReadinessStatus::Ready, summary: detail, remediation: Vec::new() }
                }
                InputBackendKind::LinuxYdotool => ReadinessCheck {
                    status: ReadinessStatus::Ready,
                    summary: "Wayland input ready via ydotool 1.x fallback (ydotoold socket reachable)".into(),
                    remediation: Vec::new(),
                },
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

                    if !linux.portal.session_bus_available {
                        issues.push("D-Bus session bus unavailable");
                    } else if !linux.portal.portal_service_running && linux.portal.portal_service_activatable {
                        issues.push("XDG Desktop Portal is activatable but not running");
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

                    ReadinessCheck {
                        status: ReadinessStatus::Unavailable,
                        summary: format!("No Wayland input backend available: {}", issues.join("; ")),
                        remediation,
                    }
                }
            }
        }
        DisplayServer::X11 => {
            if let Some(linux) = linux {
                if input_backend == InputBackendKind::LinuxPerfuncted {
                    return evaluate_perfuncted_readiness(display_server, linux);
                }
                if !linux.x11.server_reachable {
                    return ReadinessCheck {
                        status: ReadinessStatus::Unavailable,
                        summary: "X11 input unavailable: X11 server unreachable on $DISPLAY".into(),
                        remediation: vec![
                            "Verify your X11 display and Xauthority: echo \"$DISPLAY\" && xauth list".into(),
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

fn evaluate_audio_readiness(audio_devices: &[AudioDeviceSummary], is_linux: bool) -> ReadinessCheck {
    let inputs = audio_devices.iter().filter(|d| d.is_input).count();
    let outputs = audio_devices.iter().filter(|d| !d.is_input).count();

    if inputs > 0 && outputs > 0 {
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
        LinuxCapabilities, LinuxPerfunctedProbe, LinuxPipeWireProbe, LinuxPortalProbe, LinuxSessionProbe,
        LinuxUinputProbe, LinuxX11Probe, LinuxYdotoolProbe, parse_remote_desktop_properties,
        parse_screencast_properties, pipewire_socket_candidates, sanitize_session_type,
    };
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
    const PIPEWIRE_SOCKET_PROBE_TIMEOUT: Duration = Duration::from_millis(200);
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

    fn has_session_dbus_hint(dbus_addr: Option<&OsStr>, xdg_runtime_dir: Option<&OsStr>) -> bool {
        if dbus_addr.is_some_and(|v| !v.is_empty()) {
            return true;
        }
        if let Some(runtime_dir) = xdg_runtime_dir.filter(|v| !v.is_empty()) {
            return is_socket_file(&PathBuf::from(runtime_dir).join("bus"));
        }
        false
    }

    pub(crate) fn probe_linux_capabilities() -> LinuxCapabilities {
        let session = probe_session();
        let portal = probe_portal();
        let pipewire = probe_pipewire();
        let x11 = probe_x11(session.x11_display_set);
        let ydotool = probe_ydotool();
        let perfuncted = probe_perfuncted();

        LinuxCapabilities { session, portal, pipewire, x11, ydotool, perfuncted }
    }

    fn probe_session() -> LinuxSessionProbe {
        let xdg_session_type = sanitize_session_type(std::env::var("XDG_SESSION_TYPE").ok().as_deref());
        let wayland_display_set = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
            || std::env::var_os("WAYLAND_SOCKET").is_some_and(|v| !v.is_empty())
            || display::has_inherited_wayland_connection();
        let x11_display_set = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        LinuxSessionProbe { xdg_session_type, wayland_display_set, x11_display_set }
    }

    fn probe_portal() -> LinuxPortalProbe {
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

    fn probe_portal_dbus_blocking(timeout: Duration, libei_socket_reachable: bool) -> LinuxPortalProbe {
        let mut out = LinuxPortalProbe { libei_socket_reachable, ..LinuxPortalProbe::default() };
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_io().enable_time().build() else {
            return out;
        };

        let probed = rt.block_on(async move {
            let future = async move {
                // Fresh per-probe zbus connection so we never populate ashpd's process-global OnceLock.
                let conn = ashpd::zbus::Connection::session().await.ok()?;
                out.session_bus_available = true;

                // Read activatable service names without starting any service.
                if let Ok(reply) = conn
                    .call_method(
                        Some(DBUS_BUS_NAME),
                        DBUS_OBJECT_PATH,
                        Some(DBUS_BUS_NAME),
                        "ListActivatableNames",
                        &(),
                    )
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
                    return Some(out);
                };
                out.portal_service_running = true;

                // Query ScreenCast and RemoteDesktop properties directly on the unique owner name.
                if let Some(props) = get_portal_properties(&conn, &owner, PORTAL_SCREENCAST_IFACE).await {
                    let version = props.get("version").and_then(|v| u32::try_from(v).ok());
                    let sources = props.get("AvailableSourceTypes").and_then(|v| u32::try_from(v).ok());
                    out.screencast = parse_screencast_properties(version, sources, !props.is_empty());
                }

                if let Some(props) = get_portal_properties(&conn, &owner, PORTAL_REMOTE_DESKTOP_IFACE).await {
                    let version = props.get("version").and_then(|v| u32::try_from(v).ok());
                    let devices = props.get("AvailableDeviceTypes").and_then(|v| u32::try_from(v).ok());
                    out.remote_desktop = parse_remote_desktop_properties(version, devices, !props.is_empty());
                }

                Some(out)
            };

            tokio::time::timeout(timeout, future).await.ok().flatten()
        });

        probed.unwrap_or(LinuxPortalProbe { libei_socket_reachable, ..LinuxPortalProbe::default() })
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
            PIPEWIRE_SOCKET_PROBE_TIMEOUT,
        )
    }

    pub(super) fn probe_pipewire_from(
        pipewire_remote: Option<&OsStr>,
        pipewire_runtime_dir: Option<&OsStr>,
        xdg_runtime_dir: Option<&OsStr>,
        timeout: Duration,
    ) -> LinuxPipeWireProbe {
        let candidates = pipewire_socket_candidates(pipewire_remote, pipewire_runtime_dir, xdg_runtime_dir);
        let mut socket_present = false;
        for path in candidates {
            if is_socket_file(&path) {
                socket_present = true;
            }
            if wayland_portal::connect_unix_stream_with_timeout(&path, timeout).is_ok() {
                return LinuxPipeWireProbe { socket_present: true, socket_reachable: true };
            }
        }
        LinuxPipeWireProbe { socket_present, socket_reachable: false }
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
        let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
            return LinuxUinputProbe { exists: true, readable: false, writable: false };
        };
        // SAFETY: `c_path` is a valid NUL-terminated path; `faccessat` performs a read-only permission check.
        let readable = unsafe { libc::faccessat(libc::AT_FDCWD, c_path.as_ptr(), libc::R_OK, libc::AT_EACCESS) } == 0;
        // SAFETY: same valid NUL-terminated path; `AT_EACCESS` checks effective UID/GID without opening `/dev/uinput`.
        let writable = unsafe { libc::faccessat(libc::AT_FDCWD, c_path.as_ptr(), libc::W_OK, libc::AT_EACCESS) } == 0;
        LinuxUinputProbe { exists: true, readable, writable }
    }

    fn probe_ydotool() -> LinuxYdotoolProbe {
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
        let cli_compatible = if binary_found {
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
    use super::*;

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
                },
                remote_desktop: PortalRemoteDesktopProbe {
                    present: true,
                    version: Some(2),
                    supports_eis: true,
                    supports_pointer_and_keyboard: Some(true),
                },
                libei_socket_reachable: false,
            },
            pipewire: LinuxPipeWireProbe { socket_present: true, socket_reachable: true },
            x11: LinuxX11Probe::default(),
            ydotool: LinuxYdotoolProbe::default(),
            perfuncted: LinuxPerfunctedProbe::default(),
        };

        assert!(linux.portal.is_eis_ready());
        let readiness = evaluate_platform_readiness(
            DisplayServer::Wayland,
            InputBackendKind::LinuxWaylandPortal,
            &[sample_display()],
            &sample_audio_both(),
            Some(&linux),
        );
        assert_eq!(readiness.capture.status, ReadinessStatus::Ready);
        assert!(readiness.capture.remediation.is_empty());
        assert_eq!(readiness.input.status, ReadinessStatus::Ready);
        assert!(readiness.input.remediation.is_empty());
        assert_eq!(readiness.audio.status, ReadinessStatus::Ready);
        assert!(readiness.audio.remediation.is_empty());
    }

    #[test]
    fn wayland_degraded_when_portal_is_activatable_but_not_running_and_input_uses_ydotool() {
        let linux = LinuxCapabilities {
            session: LinuxSessionProbe {
                xdg_session_type: Some("wayland".into()),
                wayland_display_set: true,
                x11_display_set: false,
            },
            portal: LinuxPortalProbe {
                session_bus_available: true,
                portal_service_running: false,
                portal_service_activatable: true,
                ..LinuxPortalProbe::default()
            },
            pipewire: LinuxPipeWireProbe { socket_present: true, socket_reachable: true },
            x11: LinuxX11Probe::default(),
            ydotool: LinuxYdotoolProbe {
                binary_found: true,
                socket_present: true,
                socket_reachable: true,
                cli_compatible: Some(true),
                uinput: LinuxUinputProbe { exists: true, readable: true, writable: true },
            },
            perfuncted: LinuxPerfunctedProbe::default(),
        };

        assert!(linux.ydotool.is_ready());
        let readiness = evaluate_platform_readiness(
            DisplayServer::Wayland,
            InputBackendKind::LinuxYdotool,
            &[sample_display()],
            &sample_audio_both(),
            Some(&linux),
        );
        assert_eq!(readiness.capture.status, ReadinessStatus::Degraded);
        assert!(readiness.capture.remediation.iter().any(|h| h.contains("systemctl --user start xdg-desktop-portal")));
        assert_eq!(readiness.input.status, ReadinessStatus::Ready);
    }

    #[test]
    fn wayland_unavailable_emits_pipewire_portal_and_uinput_remediation_hints() {
        let linux = LinuxCapabilities {
            session: LinuxSessionProbe {
                xdg_session_type: Some("wayland".into()),
                wayland_display_set: true,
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
            pipewire: LinuxPipeWireProbe { socket_present: false, socket_reachable: false },
            x11: LinuxX11Probe::default(),
            ydotool: LinuxYdotoolProbe {
                binary_found: true,
                socket_present: false,
                socket_reachable: false,
                cli_compatible: None,
                uinput: LinuxUinputProbe { exists: true, readable: false, writable: false },
            },
            perfuncted: LinuxPerfunctedProbe::default(),
        };

        let readiness = evaluate_platform_readiness(
            DisplayServer::Wayland,
            InputBackendKind::Unavailable,
            &[sample_display()],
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
    fn x11_readiness_checks_xtest_and_mit_shm_fallback() {
        let linux_ready = LinuxCapabilities {
            session: LinuxSessionProbe {
                xdg_session_type: Some("x11".into()),
                wayland_display_set: false,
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

        let readiness = evaluate_platform_readiness(
            DisplayServer::X11,
            InputBackendKind::Enigo,
            &[sample_display()],
            &sample_audio_both(),
            Some(&linux_ready),
        );
        assert_eq!(readiness.capture.status, ReadinessStatus::Ready);
        assert!(readiness.capture.summary.contains("GetImage fallback"));
        assert_eq!(readiness.input.status, ReadinessStatus::Ready);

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
            &[sample_display()],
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
        let readiness =
            evaluate_platform_readiness(DisplayServer::Headless, InputBackendKind::DryRun, &[], &[], Some(&linux));
        assert_eq!(readiness.capture.status, ReadinessStatus::Unavailable);
        assert!(readiness.capture.remediation.iter().any(|h| h.contains("--no-video")));
        assert_eq!(readiness.input.status, ReadinessStatus::Unavailable);
        assert!(readiness.input.remediation.iter().any(|h| h.contains("--dry-run")));
        assert_eq!(readiness.audio.status, ReadinessStatus::Unavailable);
    }

    #[test]
    fn perfuncted_readiness_rejects_writable_uinput_or_missing_binary() {
        let linux = LinuxCapabilities {
            ydotool: LinuxYdotoolProbe {
                uinput: LinuxUinputProbe { exists: true, readable: true, writable: true },
                ..LinuxYdotoolProbe::default()
            },
            perfuncted: LinuxPerfunctedProbe { selected: true, binary_found: false },
            ..LinuxCapabilities::default()
        };
        let readiness = evaluate_platform_readiness(
            DisplayServer::Wayland,
            InputBackendKind::LinuxPerfuncted,
            &[sample_display()],
            &sample_audio_both(),
            Some(&linux),
        );
        assert_eq!(readiness.input.status, ReadinessStatus::Unavailable);
        assert!(readiness.input.summary.contains("/dev/uinput"));
        assert!(readiness.input.summary.contains("`pf`"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn probe_pipewire_detects_live_stale_and_missing_sockets() {
        use std::os::unix::net::UnixListener;
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!(
            "opendyv-pw-probe-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("pipewire-0");

        // Missing socket
        let missing = live::probe_pipewire_from(None, None, Some(dir.as_os_str()), Duration::from_millis(100));
        assert_eq!(missing, LinuxPipeWireProbe { socket_present: false, socket_reachable: false });

        // Live listening socket
        let listener = UnixListener::bind(&sock_path).unwrap();
        let live_probe = live::probe_pipewire_from(None, None, Some(dir.as_os_str()), Duration::from_millis(100));
        assert_eq!(live_probe, LinuxPipeWireProbe { socket_present: true, socket_reachable: true });

        // Stale socket file after listener drops
        drop(listener);
        let stale = live::probe_pipewire_from(None, None, Some(dir.as_os_str()), Duration::from_millis(100));
        assert_eq!(stale, LinuxPipeWireProbe { socket_present: true, socket_reachable: false });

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
            // Read client X11 connection setup (12-byte header).
            let mut setup_hdr = [0u8; 12];
            server_stream.read_exact(&mut setup_hdr).unwrap();
            assert_eq!(setup_hdr[0], b'l'); // little-endian
            let auth_name_len = u16::from_le_bytes([setup_hdr[6], setup_hdr[7]]) as usize;
            let auth_data_len = u16::from_le_bytes([setup_hdr[8], setup_hdr[9]]) as usize;
            let padded_auth = ((auth_name_len + 3) & !3) + ((auth_data_len + 3) & !3);
            if padded_auth > 0 {
                let mut discard = vec![0u8; padded_auth];
                server_stream.read_exact(&mut discard).unwrap();
            }

            // Minimal valid X11 setup success reply (little-endian, 0 pixmap formats, 1 minimal screen).
            // Header: 8 bytes + body (32 fixed + 0 vendor + 0 formats + 40 screen = 72 bytes = 18 4-byte units).
            let mut reply = vec![0u8; 8 + 72];
            reply[0] = 1; // Success
            reply[2..4].copy_from_slice(&11u16.to_le_bytes()); // protocol major
            reply[6..8].copy_from_slice(&18u16.to_le_bytes()); // additional data length in 4-byte units
            reply[12..16].copy_from_slice(&0x0020_0000u32.to_le_bytes()); // resource_id_base
            reply[16..20].copy_from_slice(&0x001f_ffffu32.to_le_bytes()); // resource_id_mask
            reply[26..28].copy_from_slice(&65535u16.to_le_bytes()); // maximum_request_length
            reply[28] = 1; // roots_len
            reply[29] = 0; // pixmap_formats_len
            reply[32] = 32; // bitmap_format_scanline_unit
            reply[33] = 32; // bitmap_format_scanline_pad
            reply[34] = 8; // min_keycode
            reply[35] = 255; // max_keycode
            server_stream.write_all(&reply).unwrap();

            // Handle two QueryExtension (opcode 98) requests: XTEST -> present=1, MIT-SHM -> present=0.
            for seq in 1u16..=2 {
                let mut req_hdr = [0u8; 8];
                server_stream.read_exact(&mut req_hdr).unwrap();
                assert_eq!(req_hdr[0], 98); // QueryExtension opcode
                let total_len = (u16::from_le_bytes([req_hdr[2], req_hdr[3]]) as usize) * 4;
                let name_len = u16::from_le_bytes([req_hdr[4], req_hdr[5]]) as usize;
                let mut body = vec![0u8; total_len - 8];
                server_stream.read_exact(&mut body).unwrap();
                let name = &body[..name_len];

                let present = u8::from(name == b"XTEST");
                let mut ext_reply = [0u8; 32];
                ext_reply[0] = 1; // Reply
                ext_reply[2..4].copy_from_slice(&seq.to_le_bytes());
                ext_reply[8] = present;
                ext_reply[9] = if present == 1 { 132 } else { 0 }; // major opcode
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
}
