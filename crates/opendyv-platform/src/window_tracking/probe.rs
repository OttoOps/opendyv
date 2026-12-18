#[cfg(target_os = "macos")]
use super::CoreGraphicsWindowTracker;
#[cfg(target_os = "windows")]
use super::Win32WindowTracker;
#[cfg(target_os = "linux")]
use super::{SwayWindowTracker, X11WindowTracker};
use super::{WindowSnapshot, WindowSource, WindowTracker, WindowTrackingCapability, WindowTrackingProbe};
use crate::DisplayServer;

pub(super) const NO_GEOMETRY: &str = "this Wayland desktop does not tell applications where windows are, so app, \
     title, unknown-window, self and notification rules cannot run on full-display capture; use region masks or a \
     spotlight, the curtain, the portal window lens, or --ghost";
pub(super) const NO_SESSION: &str = "no graphical session to read windows from";
#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
const NOT_IMPLEMENTED: &str = "window tracking is not implemented on this platform yet";
#[cfg(any(target_os = "linux", test))]
pub(super) const SWAY_LIMITS: [&str; 2] = [
    "sway does not report popups, layer-shell surfaces or notifications, so a protected window on an output \
     protects that whole output",
    "the notification shield is unavailable; mask the notification corner with a region instead",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Backend {
    X11,
    Sway,
    Win32,
    CoreGraphics,
    Unavailable(&'static str),
}

/// Picks the session's window backend from the detected display server.
///
/// A native Wayland session never falls back to X11 through XWayland: only sway IPC can stand in
/// for its windows. Windows uses Win32 and macOS uses CoreGraphics.
pub(super) fn backend(server: DisplayServer, has_swaysock: bool) -> Backend {
    match server {
        DisplayServer::X11 => Backend::X11,
        DisplayServer::Wayland if has_swaysock => Backend::Sway,
        DisplayServer::Wayland => Backend::Unavailable(NO_GEOMETRY),
        DisplayServer::Windows => Backend::Win32,
        DisplayServer::MacOS => Backend::CoreGraphics,
        DisplayServer::Headless => Backend::Unavailable(NO_SESSION),
    }
}

#[cfg(target_os = "linux")]
fn session_backend() -> Backend {
    backend(crate::detect_display_server(), crate::display::has_nonempty_env("SWAYSOCK"))
}

pub(super) fn snapshot() -> (WindowTrackingProbe, Option<WindowSnapshot>) {
    #[cfg(target_os = "linux")]
    {
        match session_backend() {
            Backend::X11 => read_snapshot(WindowSource::X11, Ok(X11WindowTracker::new(None)), &[]),
            Backend::Sway => read_snapshot(WindowSource::Sway, SwayWindowTracker::from_env(), &SWAY_LIMITS),
            Backend::Win32 | Backend::CoreGraphics => (unavailable(None, NO_SESSION.into()), None),
            Backend::Unavailable(reason) => (unavailable(None, reason.into()), None),
        }
    }
    #[cfg(target_os = "windows")]
    {
        match backend(crate::detect_display_server(), false) {
            Backend::Win32 => {
                read_snapshot(WindowSource::Win32, Ok(Win32WindowTracker::new()), &super::windows::WIN32_LIMITS)
            }
            Backend::Unavailable(reason) => (unavailable(None, reason.into()), None),
            _ => (unavailable(None, NO_SESSION.into()), None),
        }
    }
    #[cfg(target_os = "macos")]
    {
        match backend(crate::detect_display_server(), false) {
            Backend::CoreGraphics => read_snapshot(
                WindowSource::CoreGraphics,
                Ok(CoreGraphicsWindowTracker::new()),
                &super::macos::MACOS_LIMITS,
            ),
            Backend::Unavailable(reason) => (unavailable(None, reason.into()), None),
            _ => (unavailable(None, NO_SESSION.into()), None),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        (unavailable(None, NOT_IMPLEMENTED.into()), None)
    }
}

pub(super) fn tracker() -> Result<Box<dyn WindowTracker>, String> {
    #[cfg(target_os = "linux")]
    {
        match session_backend() {
            Backend::X11 => Ok(Box::new(X11WindowTracker::new(None))),
            Backend::Sway => Ok(Box::new(SwayWindowTracker::from_env()?)),
            Backend::Win32 | Backend::CoreGraphics => Err(NO_SESSION.into()),
            Backend::Unavailable(reason) => Err(reason.into()),
        }
    }
    #[cfg(target_os = "windows")]
    {
        match backend(crate::detect_display_server(), false) {
            Backend::Win32 => Ok(Box::new(Win32WindowTracker::new())),
            Backend::Unavailable(reason) => Err(reason.into()),
            _ => Err(NO_SESSION.into()),
        }
    }
    #[cfg(target_os = "macos")]
    {
        match backend(crate::detect_display_server(), false) {
            Backend::CoreGraphics => Ok(Box::new(CoreGraphicsWindowTracker::new())),
            Backend::Unavailable(reason) => Err(reason.into()),
            _ => Err(NO_SESSION.into()),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        Err(NOT_IMPLEMENTED.into())
    }
}

fn read_snapshot<T: WindowTracker>(
    source: WindowSource,
    tracker: Result<T, String>,
    limits: &[&str],
) -> (WindowTrackingProbe, Option<WindowSnapshot>) {
    let reading = tracker.and_then(|tracker| {
        let query = tracker.query()?;
        let snapshot = WindowSnapshot::new(0, query).map_err(|error| error.to_string())?;
        Ok((snapshot.capability().clone(), snapshot))
    });
    match reading {
        Ok((capability, snapshot)) => (
            WindowTrackingProbe {
                capability,
                source: Some(source),
                limits: limits.iter().map(|&limit| limit.to_owned()).collect(),
            },
            Some(snapshot),
        ),
        Err(reason) => (unavailable(Some(source), reason), None),
    }
}

#[cfg(test)]
fn read<T: WindowTracker>(source: WindowSource, tracker: Result<T, String>, limits: &[&str]) -> WindowTrackingProbe {
    read_snapshot(source, tracker, limits).0
}

fn unavailable(source: Option<WindowSource>, reason: String) -> WindowTrackingProbe {
    WindowTrackingProbe { capability: WindowTrackingCapability::Unavailable { reason }, source, limits: Vec::new() }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::window_tracking::{WindowId, WindowInfo, WindowQuery};

    #[test]
    fn each_session_picks_one_source_and_wayland_never_falls_back_to_x11() {
        assert_eq!(backend(DisplayServer::X11, false), Backend::X11);
        assert_eq!(backend(DisplayServer::X11, true), Backend::X11);
        assert_eq!(backend(DisplayServer::Wayland, true), Backend::Sway);
        for _ in 0..2 {
            assert_eq!(backend(DisplayServer::Wayland, false), Backend::Unavailable(NO_GEOMETRY));
        }
        assert_eq!(backend(DisplayServer::Windows, false), Backend::Win32);
        assert_eq!(backend(DisplayServer::Windows, true), Backend::Win32);
        assert_eq!(backend(DisplayServer::MacOS, false), Backend::CoreGraphics);
        assert_eq!(backend(DisplayServer::MacOS, true), Backend::CoreGraphics);
        assert_eq!(backend(DisplayServer::Headless, true), Backend::Unavailable(NO_SESSION));
        for alternative in ["region masks", "spotlight", "the curtain", "portal window lens", "--ghost"] {
            assert!(NO_GEOMETRY.contains(alternative), "{alternative}");
        }
    }

    struct Fake(Result<Vec<WindowInfo>, String>);

    impl WindowTracker for Fake {
        fn capability(&self) -> WindowTrackingCapability {
            WindowTrackingCapability::Full
        }

        fn query(&self) -> Result<WindowQuery, String> {
            Ok(WindowQuery {
                taken_at: Instant::now(),
                capability: WindowTrackingCapability::Full,
                windows: self.0.clone()?,
                shown_workspaces: Vec::new(),
                focus_known: true,
                popups_known: false,
            })
        }
    }

    #[test]
    fn a_probe_reports_its_source_and_fails_with_the_reading() {
        let probe = read(WindowSource::Sway, Ok(Fake(Ok(Vec::new()))), &SWAY_LIMITS);
        assert_eq!(probe.capability, WindowTrackingCapability::Full);
        assert_eq!((probe.source, probe.limits.len()), (Some(WindowSource::Sway), 2));

        let win = read(WindowSource::Win32, Ok(Fake(Ok(Vec::new()))), &super::super::windows::WIN32_LIMITS);
        assert_eq!(win.capability, WindowTrackingCapability::Full);
        assert_eq!((win.source, win.limits.len()), (Some(WindowSource::Win32), 2));

        let mac = read(WindowSource::CoreGraphics, Ok(Fake(Ok(Vec::new()))), &super::super::macos::MACOS_LIMITS);
        assert_eq!(mac.capability, WindowTrackingCapability::Full);
        assert_eq!((mac.source, mac.limits.len()), (Some(WindowSource::CoreGraphics), 2));

        let mac_denied = read(
            WindowSource::CoreGraphics,
            Ok(Fake(Err(super::super::macos::SCREEN_RECORDING_REQUIRED.into()))),
            &super::super::macos::MACOS_LIMITS,
        );
        assert!(matches!(
            mac_denied.capability,
            WindowTrackingCapability::Unavailable { ref reason } if reason.contains("Screen Recording")
        ));
        assert!(mac_denied.limits.is_empty() && mac_denied.source == Some(WindowSource::CoreGraphics));

        let failed = read(WindowSource::Sway, Ok(Fake(Err("sway did not answer in time".into()))), &SWAY_LIMITS);
        let reason = "sway did not answer in time".to_owned();
        assert_eq!(failed.capability, WindowTrackingCapability::Unavailable { reason });
        assert!(failed.limits.is_empty() && failed.source == Some(WindowSource::Sway));

        let twin = WindowInfo { id: WindowId(1), ..WindowInfo::default() };
        let invalid = read(WindowSource::X11, Ok(Fake(Ok(vec![twin.clone(), WindowInfo { z_index: 1, ..twin }]))), &[]);
        assert!(
            matches!(invalid.capability, WindowTrackingCapability::Unavailable { reason } if reason.contains("twice"))
        );

        let missing = read::<Fake>(WindowSource::Sway, Err("$SWAYSOCK is not set".into()), &SWAY_LIMITS);
        assert_eq!(missing.capability, WindowTrackingCapability::Unavailable { reason: "$SWAYSOCK is not set".into() });
    }
}
