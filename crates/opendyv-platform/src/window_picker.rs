use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
#[cfg(target_os = "linux")]
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde::Serialize;

use crate::DisplayServer;
use crate::ghost::GhostTarget;
use crate::privacy::{AppMatch, WindowIdentity};
use crate::window_tracking::WindowSnapshot;
use crate::window_tracking::{WindowId, WindowInfo, WindowRect, WindowSource, WindowType};

mod fallback;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "linux")]
mod x11;

pub use fallback::{
    FallbackAppEntry, FallbackAppSource, PickerFallback, PortalWindowLensFallback, collect_picker_fallback,
    discover_fallback_apps, discover_fallback_apps_from, discover_installed_desktop_apps,
};

#[cfg(target_os = "linux")]
const UNSUPPORTED_WAYLAND_REASON: &str = "this Wayland compositor does not expose window geometry or global click-to-target selection; use the XDG ScreenCast window portal App Lens or choose an application from the local list instead";
const MAX_TRANSIENT_HOPS: usize = 16;

/// Local-only identity of a window targeted by the interactive window picker.
///
/// Titles stay local for CLI display and GUI confirmation and are redacted from `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct PickedWindow {
    pub id: WindowId,
    pub source: WindowSource,
    pub app_id: Option<String>,
    pub wm_class: Option<String>,
    pub wm_instance: Option<String>,
    pub executable: Option<String>,
    pub bundle_id: Option<String>,
    pub title: Option<String>,
    pub pid: Option<u32>,
    pub bounds: WindowRect,
    pub workspace: Option<String>,
    pub window_type: WindowType,
    pub is_self: bool,
    pub is_notification: bool,
    pub is_auth_prompt: bool,
}

impl PickedWindow {
    pub fn from_window(source: WindowSource, window: &WindowInfo) -> Self {
        Self {
            id: window.id,
            source,
            app_id: window.app_id.clone(),
            wm_class: window.wm_class.clone(),
            wm_instance: window.wm_instance.clone(),
            executable: window.executable.clone(),
            bundle_id: window.bundle_id.clone(),
            title: window.title.clone(),
            pid: window.pid,
            bounds: window.bounds,
            workspace: window.workspace.clone(),
            window_type: window.window_type,
            is_self: window.is_self,
            is_notification: window.is_notification,
            is_auth_prompt: window.is_auth_prompt,
        }
    }

    pub fn identity(&self) -> WindowIdentity<'_> {
        WindowIdentity {
            app_id: self.app_id.as_deref(),
            wm_class: self.wm_class.as_deref(),
            wm_instance: self.wm_instance.as_deref(),
            executable: self.executable.as_deref(),
            bundle_id: self.bundle_id.as_deref(),
            title: self.title.as_deref(),
        }
    }

    /// Preferred single-field identity `(field_name, value)` for rule creation, matching
    /// `PendingWindow` precedence (`app_id`, `bundle_id`, `wm_class`, `executable`, `wm_instance`).
    ///
    /// Rejects empty values, path-qualified executables, and strings containing control or BiDi
    /// override characters so rules never guess or persist malformed targets.
    pub fn primary_identity_spec(&self) -> Option<(&'static str, &str)> {
        fn valid(value: Option<&str>) -> Option<&str> {
            value
                .map(str::trim)
                .filter(|value| !value.is_empty() && !value.chars().any(fallback::is_disallowed_identity_char))
        }
        if let Some(app_id) = valid(self.app_id.as_deref()) {
            return Some(("app_id", app_id));
        }
        if let Some(bundle_id) = valid(self.bundle_id.as_deref()) {
            return Some(("bundle_id", bundle_id));
        }
        if let Some(wm_class) = valid(self.wm_class.as_deref()) {
            return Some(("wm_class", wm_class));
        }
        if let Some(executable) = valid(self.executable.as_deref()).filter(|value| !value.contains(['/', '\\'])) {
            return Some(("executable", executable));
        }
        if let Some(wm_instance) = valid(self.wm_instance.as_deref()) {
            return Some(("wm_class", wm_instance));
        }
        None
    }

    /// Preferred single-field `AppMatch` for persisting or previewing a rule for this window.
    pub fn primary_app_match(&self) -> Option<AppMatch> {
        let (field, value) = self.primary_identity_spec()?;
        let value = Some(value.to_owned());
        match field {
            "app_id" => Some(AppMatch { app_id: value, ..AppMatch::default() }),
            "bundle_id" => Some(AppMatch { bundle_id: value, ..AppMatch::default() }),
            "wm_class" => Some(AppMatch { wm_class: value, ..AppMatch::default() }),
            "executable" => Some(AppMatch { executable: value, ..AppMatch::default() }),
            _ => None,
        }
    }

    /// Best local application display identifier (never falls back to the window title).
    pub fn display_name(&self) -> Option<&str> {
        self.primary_identity_spec().map(|(_, value)| value)
    }
}

impl fmt::Debug for PickedWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PickedWindow")
            .field("id", &self.id)
            .field("source", &self.source)
            .field("app_id", &self.app_id)
            .field("wm_class", &self.wm_class)
            .field("wm_instance", &self.wm_instance)
            .field("executable", &self.executable)
            .field("bundle_id", &self.bundle_id)
            .field("title", &self.title.as_ref().map(|_| "<redacted>"))
            .field("pid", &self.pid)
            .field("bounds", &self.bounds)
            .field("workspace", &self.workspace)
            .field("window_type", &self.window_type)
            .field("is_self", &self.is_self)
            .field("is_notification", &self.is_notification)
            .field("is_auth_prompt", &self.is_auth_prompt)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PickerCancellation {
    Escape,
    RightClick,
    Interrupted,
    CompositorClosed,
}

impl PickerCancellation {
    pub fn label(self) -> &'static str {
        match self {
            Self::Escape => "Escape",
            Self::RightClick => "right click",
            Self::Interrupted => "interrupted",
            Self::CompositorClosed => "compositor closed overlay",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickOutcome {
    Picked(PickedWindow),
    Cancelled(PickerCancellation),
    NoTarget { reason: String },
    Ambiguous { reason: String },
    Unsupported(PickerFallback),
}

#[derive(Debug, thiserror::Error)]
pub enum PickError {
    #[error("{0}")]
    Connection(String),
    #[error("{0}")]
    GrabFailed(String),
    #[error("{0}")]
    Tracker(String),
    #[error("{0}")]
    Protocol(String),
    #[error("timed out waiting for a window selection")]
    TimedOut,
}

#[derive(Default)]
pub struct PickOptions {
    pub cancel: Option<Arc<AtomicBool>>,
    pub timeout: Option<Duration>,
    pub on_ready: Option<Box<dyn FnOnce() + Send>>,
}

impl PickOptions {
    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn with_on_ready(mut self, on_ready: impl FnOnce() + Send + 'static) -> Self {
        self.on_ready = Some(Box::new(on_ready));
        self
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn cancel_ref(&self) -> Option<&AtomicBool> {
        self.cancel.as_deref()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn notify_ready(&mut self) {
        if let Some(callback) = self.on_ready.take() {
            callback();
        }
    }
}

impl fmt::Debug for PickOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PickOptions")
            .field("has_cancel", &self.cancel.is_some())
            .field("timeout", &self.timeout)
            .field("has_on_ready", &self.on_ready.is_some())
            .finish()
    }
}

/// Runs the interactive click-to-target window picker for the active desktop session.
///
/// On X11, grabs pointer and keyboard with a crosshair cursor without forwarding clicks or
/// cancellation. On Sway/wlroots, maps a temporary opaque overlay layer surface across all
/// outputs showing tracked top-level windows so untracked popups or layer surfaces cannot
/// occlude selection. On unsupported Wayland compositors (such as GNOME or KDE) or platforms
/// without interactive picking, returns `PickOutcome::Unsupported` with actionable fallback
/// options without hanging.
pub fn pick_window(options: PickOptions) -> Result<PickOutcome, PickError> {
    #[cfg(target_os = "linux")]
    {
        match crate::detect_display_server() {
            DisplayServer::X11 => x11::pick(None, options),
            DisplayServer::Wayland => wayland::pick_session(options),
            DisplayServer::Headless | DisplayServer::Windows | DisplayServer::MacOS => Ok(PickOutcome::Unsupported(
                collect_picker_fallback("no graphical session is active ($DISPLAY and $WAYLAND_DISPLAY are unset)"),
            )),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = options;
        let reason = match crate::detect_display_server() {
            DisplayServer::Windows | DisplayServer::MacOS => {
                "interactive click-to-target window picking is not implemented on this platform yet"
            }
            _ => "no supported graphical session is available for interactive window picking",
        };
        Ok(PickOutcome::Unsupported(collect_picker_fallback(reason)))
    }
}

/// Runs the interactive window picker directly inside a ghost desktop's Sway compositor.
pub fn pick_window_on_ghost(target: &GhostTarget, options: PickOptions) -> Result<PickOutcome, PickError> {
    #[cfg(target_os = "linux")]
    {
        let sway_socket = target
            .sway_ipc_socket()
            .ok_or_else(|| PickError::Tracker("ghost desktop has no sway IPC socket".into()))?;
        wayland::pick_target(&sway_socket, target.wayland_socket(), vec![target.display().clone()], options)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (target, options);
        Ok(PickOutcome::Unsupported(collect_picker_fallback("ghost desktops require Linux")))
    }
}

/// Resolves the topmost shown tracked window at desktop point `(x, y)` in `snapshot`.
///
/// Callers on trackers where `!snapshot.popups_known()` (such as Sway) must only use this
/// against an opaque tracked-window overlay or watch-only ghost preview so untracked popups or
/// layer surfaces cannot occlude the clicked coordinates.
pub fn resolve_window_at_point(source: WindowSource, snapshot: &WindowSnapshot, x: i32, y: i32) -> PickOutcome {
    let Some(window) = snapshot.windows().iter().find(|window| window.is_shown() && window.bounds.contains(x, y))
    else {
        return PickOutcome::NoTarget { reason: "no application window at the clicked location".into() };
    };
    if window.window_type == WindowType::Desktop {
        return PickOutcome::NoTarget {
            reason: "clicked the desktop surface rather than an application window".into(),
        };
    }
    resolve_top_level_target(source, snapshot, window)
}

/// Resolves a Sway opaque-overlay or frozen ghost-preview click by checking both the snapshot
/// rendered on the overlay/preview and a fresh live Sway snapshot at `(x, y)`. Refuses to guess
/// if windows changed in between.
pub fn resolve_sway_overlay_click(displayed: &WindowSnapshot, live: &WindowSnapshot, x: i32, y: i32) -> PickOutcome {
    let shown = resolve_window_at_point(WindowSource::Sway, displayed, x, y);
    let current = resolve_window_at_point(WindowSource::Sway, live, x, y);
    match (shown, current) {
        (PickOutcome::Picked(shown), PickOutcome::Picked(current))
            if shown.id == current.id && shown.primary_identity_spec() == current.primary_identity_spec() =>
        {
            PickOutcome::Picked(current)
        }
        (PickOutcome::NoTarget { reason }, PickOutcome::NoTarget { .. }) => PickOutcome::NoTarget { reason },
        (PickOutcome::Ambiguous { reason }, _) | (_, PickOutcome::Ambiguous { reason }) => {
            PickOutcome::Ambiguous { reason }
        }
        _ => PickOutcome::Ambiguous { reason: "windows changed under the pointer during selection; try again".into() },
    }
}

pub(crate) fn resolve_top_level_target(
    source: WindowSource,
    snapshot: &WindowSnapshot,
    window: &WindowInfo,
) -> PickOutcome {
    let picked = PickedWindow::from_window(source, window);
    if !window.is_popup() && picked.primary_app_match().is_some() {
        return PickOutcome::Picked(picked);
    }

    // For popups/menus/override-redirect surfaces (even if labelled with a distinct popup
    // WM_CLASS) and unlabelled transient subwindows, walk `transient_for` to the highest tracked
    // top-level owner without guessing from unrelated windows.
    let mut visited = BTreeSet::from([window.id]);
    let mut current = window.transient_for;
    let mut resolved_owner: Option<PickedWindow> = None;
    for _ in 0..MAX_TRANSIENT_HOPS {
        let Some(owner_id) = current else { break };
        if !visited.insert(owner_id) {
            break;
        }
        let Some(owner) = snapshot.window(owner_id) else { break };
        if owner.window_type == WindowType::Desktop {
            break;
        }
        let owner_picked = PickedWindow::from_window(source, owner);
        if owner_picked.primary_app_match().is_some() {
            resolved_owner = Some(owner_picked);
            if !owner.is_popup() && owner.transient_for.is_none() {
                break;
            }
        }
        current = owner.transient_for;
    }

    if let Some(owner) = resolved_owner {
        return PickOutcome::Picked(owner);
    }
    if picked.primary_app_match().is_some() {
        return PickOutcome::Picked(picked);
    }
    if window.is_popup() {
        return PickOutcome::Ambiguous {
            reason: "clicked popup window has no resolvable top-level application identity".into(),
        };
    }
    PickOutcome::Picked(picked)
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use std::collections::BTreeMap;
    use std::time::Instant;

    use super::*;
    use crate::window_tracking::{WindowQuery, WindowTrackingCapability};

    fn make_snapshot(windows: Vec<WindowInfo>) -> WindowSnapshot {
        WindowSnapshot::new(
            1,
            WindowQuery {
                taken_at: Instant::now(),
                capability: WindowTrackingCapability::Full,
                windows,
                shown_workspaces: Vec::new(),
                focus_known: true,
                popups_known: true,
            },
        )
        .unwrap()
    }

    fn sample_window(id: u64, z_index: u32, bounds: WindowRect) -> WindowInfo {
        WindowInfo { id: WindowId(id), bounds, z_index, is_visible: true, ..WindowInfo::default() }
    }

    #[test]
    fn picked_window_debug_redacts_title_and_prefers_identity_order() {
        let win = WindowInfo {
            id: WindowId(0x42),
            app_id: Some("org.example.Vault".into()),
            wm_class: Some("Vault".into()),
            executable: Some("vault".into()),
            title: Some("Top Secret Account 987654".into()),
            is_visible: true,
            ..WindowInfo::default()
        };
        let picked = PickedWindow::from_window(WindowSource::Sway, &win);
        let debug = format!("{picked:?}");
        assert!(!debug.contains("Top Secret Account"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
        assert_eq!(picked.primary_identity_spec(), Some(("app_id", "org.example.Vault")));
        assert_eq!(
            picked.primary_app_match(),
            Some(AppMatch { app_id: Some("org.example.Vault".into()), ..AppMatch::default() })
        );

        let x11_win = WindowInfo {
            id: WindowId(0x43),
            wm_class: Some("KeePassXC".into()),
            executable: Some("keepassxc".into()),
            is_visible: true,
            ..WindowInfo::default()
        };
        let picked_x11 = PickedWindow::from_window(WindowSource::X11, &x11_win);
        assert_eq!(picked_x11.primary_identity_spec(), Some(("wm_class", "KeePassXC")));

        let path_only = WindowInfo {
            id: WindowId(0x44),
            executable: Some("/usr/bin/secret".into()),
            is_visible: true,
            ..WindowInfo::default()
        };
        assert_eq!(PickedWindow::from_window(WindowSource::X11, &path_only).primary_identity_spec(), None);

        let win32_win = WindowInfo {
            id: WindowId(0x45),
            executable: Some("KeePassXC.exe".into()),
            title: Some("Personal Vault".into()),
            is_visible: true,
            ..WindowInfo::default()
        };
        let picked_win32 = PickedWindow::from_window(WindowSource::Win32, &win32_win);
        assert_eq!(picked_win32.primary_identity_spec(), Some(("executable", "KeePassXC.exe")));
        assert_eq!(
            picked_win32.primary_app_match(),
            Some(AppMatch { executable: Some("KeePassXC.exe".into()), ..AppMatch::default() })
        );

        let mac_win = WindowInfo {
            id: WindowId(0x46),
            bundle_id: Some("com.1password.1password".into()),
            executable: Some("1Password".into()),
            title: Some("Private Vault".into()),
            is_visible: true,
            ..WindowInfo::default()
        };
        let picked_mac = PickedWindow::from_window(WindowSource::CoreGraphics, &mac_win);
        assert_eq!(picked_mac.primary_identity_spec(), Some(("bundle_id", "com.1password.1password")));
        assert_eq!(
            picked_mac.primary_app_match(),
            Some(AppMatch { bundle_id: Some("com.1password.1password".into()), ..AppMatch::default() })
        );
    }

    #[test]
    fn resolve_window_at_point_respects_stacking_hidden_and_desktop() {
        let mut back = sample_window(1, 2, WindowRect::new(100, 100, 400, 300));
        back.app_id = Some("org.example.Back".into());
        let mut front = sample_window(2, 1, WindowRect::new(200, 150, 300, 200));
        front.app_id = Some("org.example.Front".into());
        let mut hidden = sample_window(3, 0, WindowRect::new(200, 150, 300, 200));
        hidden.app_id = Some("org.example.Hidden".into());
        hidden.is_visible = false;
        let mut desktop = sample_window(4, 3, WindowRect::new(0, 0, 1280, 800));
        desktop.window_type = WindowType::Desktop;
        desktop.app_id = Some("org.example.Desktop".into());

        let snapshot = make_snapshot(vec![hidden, front, back, desktop]);

        assert!(matches!(
            resolve_window_at_point(WindowSource::Sway, &snapshot, 250, 200),
            PickOutcome::Picked(p) if p.app_id.as_deref() == Some("org.example.Front")
        ));
        assert!(matches!(
            resolve_window_at_point(WindowSource::Sway, &snapshot, 120, 120),
            PickOutcome::Picked(p) if p.app_id.as_deref() == Some("org.example.Back")
        ));
        assert!(matches!(resolve_window_at_point(WindowSource::Sway, &snapshot, 10, 10), PickOutcome::NoTarget { .. }));
        assert!(matches!(
            resolve_window_at_point(WindowSource::Sway, &snapshot, 2000, 2000),
            PickOutcome::NoTarget { .. }
        ));
    }

    #[test]
    fn popup_without_identity_resolves_transient_owner_or_reports_ambiguous() {
        let mut owner = sample_window(10, 1, WindowRect::new(100, 100, 300, 300));
        owner.wm_class = Some("TargetApp".into());
        let mut popup = sample_window(11, 0, WindowRect::new(120, 120, 100, 80));
        popup.window_type = WindowType::PopupMenu;
        popup.is_override_redirect = true;
        popup.transient_for = Some(WindowId(10));

        let snapshot = make_snapshot(vec![popup, owner]);
        assert!(matches!(
            resolve_window_at_point(WindowSource::X11, &snapshot, 140, 140),
            PickOutcome::Picked(p) if p.id == WindowId(10) && p.wm_class.as_deref() == Some("TargetApp")
        ));

        // Unowned popup with no identity must never guess an unrelated window underneath.
        let mut orphan = sample_window(20, 0, WindowRect::new(120, 120, 100, 80));
        orphan.window_type = WindowType::PopupMenu;
        orphan.is_override_redirect = true;
        let mut cyclic_a = sample_window(30, 1, WindowRect::new(300, 300, 50, 50));
        cyclic_a.is_override_redirect = true;
        cyclic_a.transient_for = Some(WindowId(31));
        let mut cyclic_b = sample_window(31, 2, WindowRect::new(300, 300, 50, 50));
        cyclic_b.is_override_redirect = true;
        cyclic_b.transient_for = Some(WindowId(30));

        let snapshot = make_snapshot(vec![orphan, cyclic_a, cyclic_b]);
        assert!(matches!(
            resolve_window_at_point(WindowSource::X11, &snapshot, 140, 140),
            PickOutcome::Ambiguous { .. }
        ));
        assert!(matches!(
            resolve_window_at_point(WindowSource::X11, &snapshot, 310, 310),
            PickOutcome::Ambiguous { .. }
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn x11_frame_click_resolution_handles_reparenting_background_and_ambiguity() {
        let mut client_a = sample_window(0x100, 0, WindowRect::new(100, 100, 200, 150));
        client_a.wm_class = Some("AppA".into());
        let mut client_b = sample_window(0x200, 1, WindowRect::new(100, 260, 200, 150));
        client_b.wm_class = Some("AppB".into());

        let snapshot = make_snapshot(vec![client_a, client_b]);
        let frames = BTreeMap::from([(WindowId(0x100), 0x999u32), (WindowId(0x200), 0x999u32)]);

        // Clicking empty root -> NoTarget.
        assert!(matches!(x11::resolve_x11_click(0, 50, 50, &snapshot, &frames), PickOutcome::NoTarget { .. }));
        // Clicking inside client_a inside shared frame -> AppA.
        assert!(matches!(
            x11::resolve_x11_click(0x999, 150, 150, &snapshot, &frames),
            PickOutcome::Picked(p) if p.wm_class.as_deref() == Some("AppA")
        ));
        // Clicking shared frame border outside both clients -> Ambiguous (never guesses).
        assert!(matches!(x11::resolve_x11_click(0x999, 150, 255, &snapshot, &frames), PickOutcome::Ambiguous { .. }));
        // Clicking an untracked child window -> NoTarget.
        assert!(matches!(x11::resolve_x11_click(0x777, 150, 150, &snapshot, &frames), PickOutcome::NoTarget { .. }));
    }

    #[test]
    fn labelled_popup_follows_transient_for_chain_to_top_level_owner() {
        let mut main = sample_window(100, 2, WindowRect::new(50, 50, 500, 400));
        main.wm_class = Some("ParentApp".into());

        let mut dialog = sample_window(101, 1, WindowRect::new(100, 100, 300, 200));
        dialog.window_type = WindowType::Dialog;
        dialog.wm_class = Some("DialogHelper".into());
        dialog.transient_for = Some(WindowId(100));

        let mut labelled_popup = sample_window(102, 0, WindowRect::new(120, 120, 150, 90));
        labelled_popup.window_type = WindowType::PopupMenu;
        labelled_popup.is_override_redirect = true;
        labelled_popup.wm_class = Some("PopupMenuWidget".into());
        labelled_popup.transient_for = Some(WindowId(101));

        let snapshot = make_snapshot(vec![labelled_popup, dialog, main]);
        assert!(matches!(
            resolve_window_at_point(WindowSource::X11, &snapshot, 140, 140),
            PickOutcome::Picked(p) if p.id == WindowId(100) && p.wm_class.as_deref() == Some("ParentApp")
        ));

        // Standalone labelled popup with no transient_for still resolves its own identity.
        let mut standalone = sample_window(200, 0, WindowRect::new(10, 10, 100, 50));
        standalone.window_type = WindowType::PopupMenu;
        standalone.is_override_redirect = true;
        standalone.wm_class = Some("StandalonePopup".into());
        let snapshot = make_snapshot(vec![standalone]);
        assert!(matches!(
            resolve_window_at_point(WindowSource::X11, &snapshot, 20, 20),
            PickOutcome::Picked(p) if p.id == WindowId(200) && p.wm_class.as_deref() == Some("StandalonePopup")
        ));
    }

    #[test]
    fn sway_overlay_click_requires_displayed_and_live_target_to_match() {
        let mut app_a = sample_window(1, 0, WindowRect::new(100, 100, 300, 200));
        app_a.app_id = Some("org.example.Alpha".into());
        app_a.title = Some("Initial".into());

        let mut app_a_updated = app_a.clone();
        app_a_updated.title = Some("Updated".into());

        let mut app_b = sample_window(2, 0, WindowRect::new(100, 100, 300, 200));
        app_b.app_id = Some("org.example.Beta".into());

        let mut app_a_behind = app_a.clone();
        app_a_behind.z_index = 1;

        let displayed = make_snapshot(vec![app_a]);
        let live_same = make_snapshot(vec![app_a_updated]);
        let live_replaced = make_snapshot(vec![app_b, app_a_behind]);
        let live_empty = make_snapshot(Vec::new());

        assert!(matches!(
            resolve_sway_overlay_click(&displayed, &live_same, 150, 150),
            PickOutcome::Picked(p) if p.id == WindowId(1) && p.title.as_deref() == Some("Updated")
        ));
        assert!(matches!(
            resolve_sway_overlay_click(&displayed, &live_replaced, 150, 150),
            PickOutcome::Ambiguous { .. }
        ));
        assert!(matches!(resolve_sway_overlay_click(&displayed, &live_empty, 150, 150), PickOutcome::Ambiguous { .. }));
        assert!(matches!(resolve_sway_overlay_click(&live_empty, &displayed, 150, 150), PickOutcome::Ambiguous { .. }));
        assert!(matches!(resolve_sway_overlay_click(&displayed, &live_same, 10, 10), PickOutcome::NoTarget { .. }));
    }
}
