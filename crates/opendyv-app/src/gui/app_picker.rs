pub(super) mod status;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, Pos2, Rect, Stroke, Vec2, vec2};
use opendyv_auth::sanitize_diagnostic_text;
use opendyv_platform::{
    AppMatch, FallbackAppEntry, FallbackAppSource, H264ScreenCapturer, LensScope, LensTarget, PendingWindow, PickError,
    PickOptions, PickOutcome, PickedWindow, PickerFallback, PolicyEdit, PrivacyPolicyState, RuleMode, RuleScope,
    Shield, WindowSnapshot, WindowSource, WindowTrackingCapability, collect_picker_fallback,
    discover_installed_desktop_apps, pick_window, probe_window_tracking, resolve_sway_overlay_click,
    session_window_tracker, staleness_limit,
};

use super::preferences::{Access, LOCK, Panel, Policy};
use crate::preferences::{CliPrivacy, LauncherPolicy, ProfileEdit};
use crate::privacy_cli::{sanitize_local_text, sanitize_picker_fallback};
use status::{
    RulePlan, TargetApp, TrackedWindowRow, WindowBadge, allow_advisory, classify_tracked_windows,
    default_raw_title_glob, default_title_glob, desktop_name_index, fallback_matches_query, plan_app_rule,
    resolve_live_lens_rect, row_matches_query,
};

const DISCONNECTED_POLL_INTERVAL: Duration = Duration::from_millis(500);
const LIVE_REPAINT_INTERVAL: Duration = Duration::from_millis(250);

/// Context from the launcher around the interactive picker and running-windows list.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct PickerContext {
    pub active: bool,
    pub ghost: bool,
    pub has_ghost_preview: bool,
    pub no_video: bool,
    pub curtain_up: bool,
    pub cli_lens_locked: bool,
}

/// Canvas geometry for click-to-target selection inside the ghost preview.
#[derive(Debug, Clone, Copy)]
pub(super) struct GhostPreviewTarget {
    pub canvas: Rect,
    pub display: Vec2,
}

/// High-level action requested by the picker UI that `Session` executes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct PickerCommand {
    pub start_portal_lens: bool,
}

struct PendingGhostClick {
    dx: i32,
    dy: i32,
    clicked_at: Instant,
    prev_serial: u64,
}

#[derive(Default)]
enum PickWorker {
    #[default]
    Idle,
    Desktop {
        rx: mpsc::Receiver<Result<PickOutcome, PickError>>,
        cancel: Arc<AtomicBool>,
    },
    GhostPreview {
        displayed: Option<Arc<WindowSnapshot>>,
        woke: bool,
        started_at: Instant,
        pending_click: Option<PendingGhostClick>,
    },
}

impl Drop for PickWorker {
    fn drop(&mut self) {
        if let Self::Desktop { cancel, .. } = self {
            cancel.store(true, Ordering::Release);
        }
    }
}

struct DisconnectedReading {
    source: Option<WindowSource>,
    capability: WindowTrackingCapability,
    snapshot: Option<WindowSnapshot>,
}

struct DisconnectedMonitor {
    stop: Arc<AtomicBool>,
    latest: Arc<Mutex<Option<DisconnectedReading>>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl DisconnectedMonitor {
    fn start(ctx: egui::Context) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let latest = Arc::new(Mutex::new(None));
        let flag = Arc::clone(&stop);
        let store = Arc::clone(&latest);
        let thread = thread::Builder::new()
            .name("opendyv-winlist".into())
            .spawn(move || {
                let probe = probe_window_tracking();
                let source = probe.source;
                if probe.capability != WindowTrackingCapability::Full {
                    *store.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some(DisconnectedReading { source, capability: probe.capability, snapshot: None });
                    ctx.request_repaint();
                    return;
                }
                let tracker = match session_window_tracker() {
                    Ok(tracker) => tracker,
                    Err(reason) => {
                        *store.lock().unwrap_or_else(PoisonError::into_inner) = Some(DisconnectedReading {
                            source,
                            capability: WindowTrackingCapability::Unavailable { reason },
                            snapshot: None,
                        });
                        ctx.request_repaint();
                        return;
                    }
                };
                let mut serial = 0u64;
                while !flag.load(Ordering::Acquire) {
                    let reading = match tracker.query() {
                        Ok(query) => {
                            let cap = query.capability.clone();
                            serial = serial.saturating_add(1);
                            let snap = WindowSnapshot::new(serial, query).ok();
                            DisconnectedReading { source: tracker.source().or(source), capability: cap, snapshot: snap }
                        }
                        Err(reason) => DisconnectedReading {
                            source: tracker.source().or(source),
                            capability: WindowTrackingCapability::Unavailable { reason },
                            snapshot: None,
                        },
                    };
                    *store.lock().unwrap_or_else(PoisonError::into_inner) = Some(reading);
                    ctx.request_repaint();
                    for _ in 0..10 {
                        if flag.load(Ordering::Acquire) {
                            break;
                        }
                        thread::sleep(DISCONNECTED_POLL_INTERVAL / 10);
                    }
                }
            })
            .ok();
        Self { stop, latest, thread }
    }

    fn reading(&self) -> Option<(Option<WindowSource>, WindowTrackingCapability, Option<WindowSnapshot>)> {
        let guard = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        guard.as_ref().map(|r| (r.source, r.capability.clone(), r.snapshot.clone()))
    }
}

impl Drop for DisconnectedMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Default)]
enum FallbackLoad {
    #[default]
    Idle,
    Loading(mpsc::Receiver<PickerFallback>),
    Ready(PickerFallback),
}

#[derive(Default)]
enum DesktopNames {
    #[default]
    Idle,
    Loading(mpsc::Receiver<BTreeMap<String, String>>),
    Ready(BTreeMap<String, String>),
}

impl DesktopNames {
    fn ensure_started(&mut self, ctx: &egui::Context) {
        if !matches!(self, Self::Idle) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        if thread::Builder::new()
            .name("opendyv-desktop-names".into())
            .spawn(move || {
                let names = desktop_name_index(&discover_installed_desktop_apps());
                let _ = tx.send(names);
                ctx.request_repaint();
            })
            .is_ok()
        {
            *self = Self::Loading(rx);
        }
    }

    fn poll(&mut self) {
        let Self::Loading(rx) = self else { return };
        match rx.try_recv() {
            Ok(map) => *self = Self::Ready(map),
            Err(mpsc::TryRecvError::Disconnected) => *self = Self::Ready(BTreeMap::new()),
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    fn map(&self) -> &BTreeMap<String, String> {
        static EMPTY: BTreeMap<String, String> = BTreeMap::new();
        match self {
            Self::Ready(map) => map,
            Self::Idle | Self::Loading(_) => &EMPTY,
        }
    }
}

struct Confirmation {
    target: TargetApp,
    title_glob: String,
    initial_display_glob: String,
    raw_default_glob: String,
    scope_to_app: bool,
    error: Option<String>,
}

impl Confirmation {
    fn new(target: TargetApp) -> Self {
        let title_glob = default_title_glob(target.title.as_deref());
        let initial_display_glob = title_glob.clone();
        let raw_default_glob = default_raw_title_glob(target.raw_title.as_deref());
        let scope_to_app = target.primary_match.is_some();
        Self { target, title_glob, initial_display_glob, raw_default_glob, scope_to_app, error: None }
    }

    /// Returns the actual glob to persist/enforce: when the user leaves the sanitized prefilled
    /// display glob unedited, preserves the exact raw tracker title semantics (including repeated
    /// whitespace, NBSP, BiDi, or control characters) without rendering unsafe characters or
    /// silently broadening the pattern.
    fn effective_title_glob(&self) -> String {
        let trimmed = self.title_glob.trim();
        if trimmed == self.initial_display_glob && !self.raw_default_glob.is_empty() {
            self.raw_default_glob.clone()
        } else {
            trimmed.to_owned()
        }
    }
}

/// Interactive window picker, confirmation popover, live running-windows list, and
/// unsupported-compositor fallback shared between the launcher toolbar and Preferences.
#[derive(Default)]
pub(super) struct AppPicker {
    pub windows_open: bool,
    worker: PickWorker,
    confirmation: Option<Confirmation>,
    fallback: FallbackLoad,
    fallback_open: bool,
    desktop_names: DesktopNames,
    disconnected: Option<DisconnectedMonitor>,
    search: String,
    fallback_search: String,
    show_titles_on_shared: bool,
    was_screen_exposed: bool,
    notice: Option<String>,
    error: Option<String>,
    #[cfg(test)]
    test_snapshot: Option<(WindowSource, WindowSnapshot)>,
}

impl AppPicker {
    /// Whether the picker is armed or a local confirmation dialog is open, so `Esc` should cancel
    /// the picker/confirmation instead of stopping a running session.
    #[cfg(test)]
    pub fn captures_escape(&self) -> bool {
        !matches!(self.worker, PickWorker::Idle) || self.confirmation.is_some()
    }

    /// Consumes an `Escape` press when a picker or confirmation popover is active. Returns `true`
    /// if `Escape` was handled locally.
    pub fn handle_escape(&mut self) -> bool {
        if !matches!(self.worker, PickWorker::Idle) {
            self.cancel_pick("Selection cancelled (Escape). No preferences changed.");
            return true;
        }
        if self.confirmation.take().is_some() {
            self.notice = Some("Selection cancelled. No preferences changed.".into());
            return true;
        }
        false
    }

    pub fn is_picking(&self) -> bool {
        !matches!(self.worker, PickWorker::Idle)
    }

    pub fn is_ghost_preview_picking(&self) -> bool {
        matches!(self.worker, PickWorker::GhostPreview { .. })
    }

    /// Resets per-session title visibility so a previous "Show titles" choice cannot carry into a
    /// later session where the launcher is visible on a shared screen.
    pub fn reset_session_visibility(&mut self) {
        self.show_titles_on_shared = false;
        self.was_screen_exposed = false;
    }

    fn sync_screen_exposure(&mut self, exposed: bool) {
        if exposed && !self.was_screen_exposed {
            self.show_titles_on_shared = false;
        }
        self.was_screen_exposed = exposed;
    }

    pub fn stop(&mut self) {
        self.worker = PickWorker::Idle;
        self.disconnected = None;
        self.reset_session_visibility();
    }

    pub fn cancel_pick(&mut self, reason: impl Into<String>) {
        self.worker = PickWorker::Idle;
        self.notice = Some(reason.into());
        self.error = None;
    }

    /// Starts click-to-target window picking for either the desktop session (X11/Sway) or the
    /// live ghost preview canvas.
    pub fn start_pick(&mut self, ctx: &egui::Context, picker_ctx: PickerContext) {
        self.error = None;
        self.notice = None;
        self.confirmation = None;
        self.desktop_names.ensure_started(ctx);

        if picker_ctx.ghost {
            if picker_ctx.active && picker_ctx.has_ghost_preview {
                self.worker = PickWorker::GhostPreview {
                    displayed: None,
                    woke: false,
                    started_at: Instant::now(),
                    pending_click: None,
                };
                self.notice =
                    Some("Click a window in the ghost preview to target it (Esc or right-click to cancel).".into());
            } else {
                self.windows_open = true;
                self.notice = Some(
                    "Connect with video to click windows in the ghost preview, or connect to view ghost windows."
                        .into(),
                );
            }
            ctx.request_repaint();
            return;
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let repaint = ctx.clone();
        let spawned = thread::Builder::new().name("opendyv-winpick".into()).spawn(move || {
            let options = PickOptions::default().with_cancel(flag);
            let outcome = pick_window(options);
            let _ = tx.send(outcome);
            repaint.request_repaint();
        });
        match spawned {
            Ok(_) => {
                self.worker = PickWorker::Desktop { rx, cancel };
                self.notice = Some("Click any window to target it (Esc or right-click to cancel)…".into());
            }
            Err(err) => {
                self.error = Some(format!("Cannot start window picker: {err}"));
            }
        }
        ctx.request_repaint();
    }

    /// Opens the live running-windows list (or unsupported fallback when tracking is unavailable).
    pub fn open_windows(&mut self, ctx: &egui::Context) {
        self.windows_open = true;
        self.error = None;
        self.desktop_names.ensure_started(ctx);
        ctx.request_repaint();
    }

    /// Handles a ghost-preview crosshair hover/click over `target.canvas` mapped to ghost
    /// `target.display`. Covers the preview canvas with an opaque tracked-window map frozen from a
    /// fresh Sway snapshot (matching the desktop Sway overlay picker so stale video pixels or
    /// untracked popups can never show a different window than the map), and verifies every click
    /// against a fresh post-click Sway query before opening confirmation.
    pub fn ghost_preview_overlay(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        area: &egui::Response,
        target: GhostPreviewTarget,
        session: Option<&LauncherPolicy>,
    ) {
        let GhostPreviewTarget { canvas, display } = target;
        if !matches!(self.worker, PickWorker::GhostPreview { .. }) {
            return;
        }
        let Some(session) = session else {
            self.cancel_pick("Ghost session ended. Selection cancelled.");
            return;
        };
        session.set_watching_windows(true);
        ui.ctx().request_repaint_after(LIVE_REPAINT_INTERVAL);

        let max_age = staleness_limit(session.fps).max(Duration::from_millis(750));
        if session.window_source.is_none() {
            self.worker = PickWorker::Idle;
            self.apply_pick_outcome(PickOutcome::Ambiguous {
                reason: "ghost desktop window tracking is unavailable for this session".into(),
            });
            return;
        }
        let live_snapshot = session.provider.latest_windows();
        let mut align_error: Option<&'static str> = None;
        let (displayed, verifying_click) = match &mut self.worker {
            PickWorker::GhostPreview { displayed, woke, started_at, pending_click } => {
                if displayed.is_none() {
                    if let Some(snap) = live_snapshot.as_ref() {
                        if snap.is_failed() {
                            align_error = Some("ghost window tracking disconnected or failed; try again");
                        } else if snap.check_fresh(Instant::now(), max_age).is_ok() {
                            *displayed = Some(Arc::clone(snap));
                        } else if started_at.elapsed() >= max_age {
                            align_error = Some("ghost window tracking is stale; try again");
                        } else if !*woke {
                            *woke = true;
                            session.wake_windows();
                        }
                    } else if started_at.elapsed() >= max_age {
                        align_error = Some("ghost window tracking did not respond; try again");
                    } else if !*woke {
                        *woke = true;
                        session.wake_windows();
                    }
                }
                (displayed.clone(), pending_click.is_some())
            }
            _ => return,
        };
        if let Some(reason) = align_error {
            self.worker = PickWorker::Idle;
            self.apply_pick_outcome(PickOutcome::Ambiguous { reason: reason.into() });
            return;
        }

        if verifying_click {
            self.resolve_pending_ghost_click(ui.ctx(), session);
            if !matches!(self.worker, PickWorker::GhostPreview { .. }) {
                return;
            }
        }

        if area.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
        }

        // Cover the preview canvas opaquely so every visible window box matches `displayed` 1:1
        // and stale video frames or untracked popups can never mislead the click.
        painter.rect_filled(canvas, 0, Color32::from_rgb(15, 23, 42));

        let pointer_desktop = area
            .hover_pos()
            .or_else(|| area.interact_pointer_pos())
            .filter(|pos| canvas.contains(*pos))
            .map(|pos| canvas_to_desktop(canvas, display, &session.display, pos));

        if let Some(displayed_snap) = displayed.as_deref() {
            let hovered_id = pointer_desktop.and_then(|(dx, dy)| {
                displayed_snap.windows().iter().find(|w| w.is_shown() && w.bounds.contains(dx, dy)).map(|w| w.id)
            });
            let mut shown_any = false;
            // Paint tracked top-level windows opaquely back-to-front so the user clicks the exact
            // locked snapshot rectangles, never showing local titles on the overlay.
            for window in displayed_snap.windows().iter().rev().filter(|w| w.is_shown()) {
                let rect = desktop_to_canvas(canvas, display, &session.display, window.bounds).intersect(canvas);
                if !rect.is_positive() {
                    continue;
                }
                shown_any = true;
                let is_hovered = hovered_id == Some(window.id);
                let (fill, stroke) = if is_hovered {
                    (Color32::from_rgb(30, 64, 110), Stroke::new(2.0, Color32::from_rgb(125, 211, 252)))
                } else {
                    (Color32::from_rgb(30, 41, 59), Stroke::new(1.0, Color32::from_rgb(100, 116, 139)))
                };
                painter.rect_filled(rect, 2, fill);
                painter.rect_stroke(rect, 2, stroke, egui::StrokeKind::Inside);
                if rect.width() >= 48.0 && rect.height() >= 20.0 {
                    let picked = PickedWindow::from_window(WindowSource::Sway, window);
                    let target = TargetApp::from_picked(&picked, self.desktop_names.map());
                    let pill =
                        Rect::from_min_size(rect.min + vec2(4.0, 4.0), vec2((rect.width() - 8.0).min(200.0), 18.0));
                    painter.rect_filled(pill, 3, Color32::from_rgb(15, 23, 42));
                    painter.text(
                        pill.left_center() + vec2(6.0, 0.0),
                        egui::Align2::LEFT_CENTER,
                        &target.display_name,
                        egui::FontId::proportional(11.0),
                        if is_hovered { Color32::from_rgb(224, 242, 254) } else { Color32::from_rgb(203, 213, 225) },
                    );
                    if rect.height() >= 42.0
                        && let Some(spec) = &target.primary_spec
                    {
                        painter.text(
                            rect.min + vec2(8.0, 26.0),
                            egui::Align2::LEFT_TOP,
                            spec,
                            egui::FontId::monospace(10.0),
                            Color32::from_rgb(148, 163, 184),
                        );
                    }
                }
            }
            if !shown_any {
                painter.text(
                    canvas.center(),
                    egui::Align2::CENTER_CENTER,
                    "No open tracked windows in ghost desktop",
                    egui::FontId::proportional(12.0),
                    Color32::from_rgb(148, 163, 184),
                );
            }
        }

        // Subtle local banner at top of ghost preview while targeting.
        let banner = Rect::from_min_size(canvas.min + vec2(8.0, 8.0), vec2((canvas.width() - 16.0).max(40.0), 22.0));
        painter.rect_filled(banner, 4, Color32::from_rgba_unmultiplied(15, 23, 42, 220));
        let banner_text = if verifying_click {
            "Verifying ghost window… · Esc or right-click to cancel"
        } else if displayed.is_some() {
            "Pick mode (frozen): click a ghost window · Esc or right-click to cancel"
        } else {
            "Aligning ghost window map… · Esc or right-click to cancel"
        };
        painter.text(
            banner.left_center() + vec2(8.0, 0.0),
            egui::Align2::LEFT_CENTER,
            banner_text,
            egui::FontId::proportional(11.5),
            Color32::from_rgb(191, 219, 254),
        );

        if area.secondary_clicked() {
            self.cancel_pick("Selection cancelled (right click). No preferences changed.");
            return;
        }
        if area.clicked()
            && !verifying_click
            && let Some(pos) = area.interact_pointer_pos()
            && canvas.contains(pos)
        {
            let Some(displayed_snap) = displayed else {
                ui.ctx().request_repaint();
                return;
            };
            let (dx, dy) = canvas_to_desktop(canvas, display, &session.display, pos);
            let clicked_at = Instant::now();
            let prev_serial = live_snapshot.as_ref().map_or(displayed_snap.serial(), |s| s.serial());
            session.wake_windows();
            if let PickWorker::GhostPreview { pending_click, .. } = &mut self.worker {
                *pending_click = Some(PendingGhostClick { dx, dy, clicked_at, prev_serial });
            }
            ui.ctx().request_repaint_after(Duration::from_millis(10));
        }
    }

    fn resolve_pending_ghost_click(&mut self, ctx: &egui::Context, session: &LauncherPolicy) {
        let PickWorker::GhostPreview { displayed: Some(displayed_snap), pending_click: Some(click), .. } = &self.worker
        else {
            return;
        };
        let timeout = staleness_limit(session.fps).max(Duration::from_millis(750));
        let live = session.provider.latest_windows();
        if let Some(live_snap) = live
            && live_snap.serial() > click.prev_serial
            && live_snap.taken_at() >= click.clicked_at
        {
            let displayed_snap = Arc::clone(displayed_snap);
            let (dx, dy) = (click.dx, click.dy);
            self.worker = PickWorker::Idle;
            if live_snap.is_failed() {
                self.apply_pick_outcome(PickOutcome::Ambiguous {
                    reason: "ghost window tracking failed during selection; try again".into(),
                });
            } else {
                let outcome = resolve_sway_overlay_click(&displayed_snap, &live_snap, dx, dy);
                self.apply_pick_outcome(outcome);
            }
            ctx.request_repaint();
        } else if click.clicked_at.elapsed() >= timeout {
            self.worker = PickWorker::Idle;
            self.apply_pick_outcome(PickOutcome::Ambiguous {
                reason: "ghost window tracking did not respond to click verification; try again".into(),
            });
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(Duration::from_millis(10));
        }
    }

    /// Polls background picker/fallback/desktop-name threads and syncs live/disconnected window
    /// tracking watchers. In `--ghost` mode, never starts a host `DisconnectedMonitor`.
    pub fn poll(&mut self, ctx: &egui::Context, session: Option<&LauncherPolicy>, active: bool, ghost: bool) {
        self.desktop_names.poll();
        if let FallbackLoad::Loading(rx) = &self.fallback {
            match rx.try_recv() {
                Ok(fallback) => {
                    self.fallback = FallbackLoad::Ready(fallback);
                    ctx.request_repaint();
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.fallback = FallbackLoad::Idle;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let PickWorker::Desktop { rx, .. } = &self.worker {
            match rx.try_recv() {
                Ok(Ok(outcome)) => {
                    self.worker = PickWorker::Idle;
                    self.apply_pick_outcome(outcome);
                    ctx.request_repaint();
                }
                Ok(Err(err)) => {
                    self.worker = PickWorker::Idle;
                    self.error = Some(sanitize_diagnostic_text(&err.to_string()));
                    ctx.request_repaint();
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.worker = PickWorker::Idle;
                    self.error = Some("Window picker stopped unexpectedly.".into());
                    ctx.request_repaint();
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if matches!(self.worker, PickWorker::GhostPreview { .. }) {
            if !active {
                self.worker = PickWorker::Idle;
            } else if let Some(session) = session {
                self.resolve_pending_ghost_click(ctx, session);
            }
        }
        if !active {
            self.reset_session_visibility();
        }

        let need_windows = self.windows_open || self.is_picking() || self.confirmation.is_some();
        if let Some(session) = session {
            session.set_watching_windows(need_windows);
            self.disconnected = None;
        } else if ghost {
            // Never query host desktop windows when running in --ghost mode.
            self.disconnected = None;
        } else if need_windows {
            #[cfg(test)]
            let skip_monitor = self.test_snapshot.is_some();
            #[cfg(not(test))]
            let skip_monitor = false;
            if !skip_monitor && self.disconnected.is_none() {
                self.disconnected = Some(DisconnectedMonitor::start(ctx.clone()));
            }
        } else {
            self.disconnected = None;
        }
    }

    fn apply_pick_outcome(&mut self, outcome: PickOutcome) {
        match outcome {
            PickOutcome::Picked(picked) => {
                let target = TargetApp::from_picked(&picked, self.desktop_names.map());
                self.confirmation = Some(Confirmation::new(target));
                self.notice = None;
                self.error = None;
            }
            PickOutcome::Cancelled(reason) => {
                self.notice = Some(format!("Selection cancelled ({}). No preferences changed.", reason.label()));
                self.error = None;
            }
            PickOutcome::NoTarget { reason } => {
                self.notice = Some(sanitize_local_text(&reason));
                self.error = None;
            }
            PickOutcome::Ambiguous { reason } => {
                self.error = Some(sanitize_local_text(&reason));
                self.notice = None;
            }
            PickOutcome::Unsupported(fallback) => {
                self.fallback = FallbackLoad::Ready(fallback);
                self.fallback_open = true;
                self.notice = None;
                self.error = None;
            }
        }
    }

    fn ensure_fallback_loaded(&mut self, ctx: &egui::Context, reason: String) {
        if matches!(self.fallback, FallbackLoad::Loading(_) | FallbackLoad::Ready(_)) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let repaint = ctx.clone();
        if thread::Builder::new()
            .name("opendyv-picker-fallback".into())
            .spawn(move || {
                let fallback = collect_picker_fallback(reason);
                let _ = tx.send(fallback);
                repaint.request_repaint();
            })
            .is_ok()
        {
            self.fallback = FallbackLoad::Loading(rx);
        }
    }

    /// Renders compact live privacy targeting controls on the launcher toolbar.
    pub fn toolbar(&mut self, ui: &mut egui::Ui, panel: &mut Panel, picker_ctx: PickerContext) {
        let session = panel.live_session();
        let active_lens = session.as_ref().and_then(|s| s.provider.lens().load());
        ui.horizontal_wrapped(|ui| {
            if self.is_picking() {
                let btn = egui::Button::new(egui::RichText::new("Picking… Cancel").strong())
                    .fill(Color32::from_rgb(76, 52, 24))
                    .small();
                if ui.add(btn).clicked() {
                    self.cancel_pick("Selection cancelled. No preferences changed.");
                }
            } else if ui
                .add(egui::Button::new("Pick window").small())
                .on_hover_text(if picker_ctx.ghost {
                    "Click a window in the ghost preview to block, allow, or lens it"
                } else {
                    "Click any window on screen to block, allow, or share only that app"
                })
                .clicked()
            {
                self.start_pick(ui.ctx(), picker_ctx);
            }

            let win_label = if self.windows_open { "Windows ✓" } else { "Windows" };
            if ui
                .add(egui::Button::new(win_label).small())
                .on_hover_text("Open the live searchable running-windows list and quick privacy actions")
                .clicked()
            {
                if self.windows_open {
                    self.windows_open = false;
                } else {
                    self.open_windows(ui.ctx());
                }
            }

            let lens_release_pending = session.as_ref().is_some_and(|s| s.provider.lens().release_pending());
            if let Some(lens) = &active_lens {
                let is_portal = matches!(lens.target(), LensTarget::PortalWindow);
                let lens_text = if is_portal {
                    "App Lens: Portal (watch-only)"
                } else if lens_release_pending {
                    "App Lens: Releasing input (curtain)"
                } else if lens.is_paused() {
                    "App Lens: Paused"
                } else {
                    "App Lens: Active"
                };
                ui.colored_label(Color32::from_rgb(125, 211, 252), egui::RichText::new(lens_text).small().strong());
                let can_exit = !is_portal && !picker_ctx.cli_lens_locked;
                if ui
                    .add_enabled(can_exit, egui::Button::new("Exit lens").small())
                    .on_hover_text("Return to sharing the full display")
                    .on_disabled_hover_text(if is_portal {
                        "Portal App Lens stays active until you disconnect"
                    } else {
                        "App Lens is locked by a launch flag"
                    })
                    .clicked()
                    && let Some(session) = &session
                {
                    session.provider.lens().clear();
                    session.wake_windows();
                    self.notice = Some("Exited App Lens; sharing full display again.".into());
                    ui.ctx().request_repaint();
                }
            } else if lens_release_pending {
                ui.colored_label(
                    Color32::from_rgb(250, 204, 21),
                    egui::RichText::new("Curtain: Releasing held input").small().strong(),
                );
            }
        });
        if let Some(error) = &self.error {
            ui.add(egui::Label::new(egui::RichText::new(error).color(ui.visuals().error_fg_color).small()).truncate());
        } else if let Some(notice) = &self.notice {
            ui.add(egui::Label::new(egui::RichText::new(notice).small()).truncate());
        }
    }

    /// Renders all open picker windows: the live running-windows list, confirmation popover, and
    /// unsupported-compositor fallback dialog.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        panel: &mut Panel,
        cli: &CliPrivacy,
        picker_ctx: PickerContext,
    ) -> PickerCommand {
        let mut command = PickerCommand::default();
        if self.windows_open {
            self.show_windows_window(ctx, panel, cli, picker_ctx, &mut command);
        }
        if self.fallback_open {
            self.show_fallback_window(ctx, panel, cli, picker_ctx, &mut command);
        }
        if self.confirmation.is_some() {
            self.show_confirmation_window(ctx, panel, cli, picker_ctx);
        }
        command
    }

    fn show_windows_window(
        &mut self,
        ctx: &egui::Context,
        panel: &mut Panel,
        cli: &CliPrivacy,
        picker_ctx: PickerContext,
        command: &mut PickerCommand,
    ) {
        let mut bounds = ctx.content_rect();
        bounds.min.y += 46.0;
        let mut open = self.windows_open;
        egui::Window::new("Running windows")
            .open(&mut open)
            .collapsible(false)
            .constrain_to(bounds)
            .default_width(470.0)
            .default_height(350.0)
            .max_height((bounds.height() - 50.0).max(160.0))
            .show(ctx, |ui| {
                self.windows_ui(ui, panel, cli, picker_ctx, command);
            });
        self.windows_open = open;
    }

    fn windows_ui(
        &mut self,
        ui: &mut egui::Ui,
        panel: &mut Panel,
        cli: &CliPrivacy,
        picker_ctx: PickerContext,
        command: &mut PickerCommand,
    ) {
        let mut policy = match panel.policy(cli) {
            Access::Ready(policy) => policy,
            Access::Waiting => {
                ui.label("Waiting for the session privacy policy…");
                ui.ctx().request_repaint_after(Duration::from_millis(100));
                return;
            }
            Access::Failed => {
                ui.label("Cannot load privacy preferences. Check opendyv doctor and the launch flags.");
                if ui.button("Reload").clicked() {
                    panel.reload();
                }
                return;
            }
        };

        let state = policy.state();
        let session = policy.session();
        if session.is_some() {
            ui.ctx().request_repaint_after(LIVE_REPAINT_INTERVAL);
        }
        if policy.save_failed() {
            ui.colored_label(ui.visuals().error_fg_color, "Save failed. Retry it in Preferences.");
        }

        let live_snapshot: Option<(WindowSource, WindowSnapshot)> =
            self.resolve_snapshot(session.as_deref(), picker_ctx.ghost);
        let unavailable_reason = self.tracking_unavailable_reason(session.as_deref(), picker_ctx.ghost);

        if let Some(reason) = unavailable_reason {
            if picker_ctx.ghost {
                ui.colored_label(ui.visuals().warn_fg_color, "Ghost window tracking unavailable");
                ui.small(&reason);
                if let Some(session) = &session {
                    session.wake_windows();
                    ui.ctx().request_repaint_after(LIVE_REPAINT_INTERVAL);
                }
                return;
            }
            self.ensure_fallback_loaded(ui.ctx(), reason);
            self.render_fallback_body(ui, &mut policy, &state, picker_ctx, command);
            return;
        }

        let Some((source, snapshot)) = live_snapshot else {
            ui.label("Reading tracked windows…");
            ui.ctx().request_repaint_after(Duration::from_millis(100));
            return;
        };

        let screen_exposed = is_screen_exposed(&state, picker_ctx);
        self.sync_screen_exposure(screen_exposed);
        if screen_exposed {
            self.render_exposed_screen_banner(ui, &mut policy, &state);
        }
        let show_titles = !screen_exposed || self.show_titles_on_shared;

        // Top controls row: Pick window + Search filter.
        ui.horizontal_wrapped(|ui| {
            if self.is_picking() {
                if ui.button("Cancel pick").clicked() {
                    self.cancel_pick("Selection cancelled. No preferences changed.");
                }
            } else if ui.button("Pick window").clicked() {
                self.start_pick(ui.ctx(), picker_ctx);
            }
            ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text("Search app, ID, class, status, or title…")
                    .desired_width(220.0),
            );
            if !self.search.is_empty() && ui.small_button("Clear").clicked() {
                self.search.clear();
            }
        });

        let rows = classify_tracked_windows(
            &snapshot,
            source,
            &state,
            session.as_deref(),
            picker_ctx.curtain_up,
            self.desktop_names.map(),
        );
        let counts = badge_counts(&rows);
        ui.small(format!(
            "{} tracked · {} visible · {} lensed · {} masked · {} denied · {} pending",
            rows.len(),
            counts.visible,
            counts.lensed,
            counts.masked,
            counts.denied,
            counts.pending
        ));

        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        } else if let Some(notice) = &self.notice {
            ui.small(notice);
        }
        ui.separator();

        let filtered: Vec<TrackedWindowRow> =
            rows.into_iter().filter(|row| row_matches_query(row, &self.search, show_titles)).collect();

        if filtered.is_empty() {
            ui.label(if self.search.trim().is_empty() {
                "No open application windows reported by the compositor."
            } else {
                "No running windows match that search."
            });
            return;
        }

        let live = session.is_some();
        let allow_locked = PendingWindow::locked(&state);
        let portal_lens_active = session
            .as_ref()
            .and_then(|s| s.provider.lens().load())
            .is_some_and(|l| matches!(l.target(), LensTarget::PortalWindow));
        let can_lens_session = live
            && !picker_ctx.no_video
            && !picker_ctx.cli_lens_locked
            && !portal_lens_active
            && session.as_ref().is_some_and(|s| s.video_enabled);

        let mut quick_action: Option<QuickAction> = None;

        egui::ScrollArea::vertical().id_salt("running_windows_scroll").auto_shrink([false, false]).show(ui, |ui| {
            for row in &filtered {
                ui.push_id(row.id, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        paint_monogram(ui, &row.initials, row.badge_color);
                        ui.strong(&row.display_name);
                        paint_status_badge(ui, row.badge, &row.badge_detail);
                        if row.is_focused {
                            ui.small("focused");
                        }
                        if row.is_minimized {
                            ui.small("minimized");
                        } else if !row.is_visible {
                            ui.small("hidden");
                        }
                        if let Some(ws) = &row.workspace {
                            ui.small(format!("ws {ws}"));
                        }
                    });
                    if let Some(spec) = &row.primary_spec {
                        ui.add(egui::Label::new(egui::RichText::new(spec).monospace().size(11.0)).truncate());
                    }
                    if let Some(title) = &row.title {
                        if show_titles {
                            ui.add(egui::Label::new(egui::RichText::new(title).small()).truncate());
                        } else {
                            ui.small("Title hidden while launcher is visible on shared screen");
                        }
                    }
                    let has_identity = row.primary_match.is_some();
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(has_identity, egui::Button::new("Block always").small())
                            .on_disabled_hover_text("This window has no stable app identifier")
                            .clicked()
                        {
                            quick_action = Some(QuickAction::Rule {
                                target: TargetApp::from_picked(&row.picked, self.desktop_names.map()),
                                mode: RuleMode::Deny,
                                scope: RuleScope::Persistent,
                            });
                        }
                        if ui
                            .add_enabled(live && has_identity, egui::Button::new("Block session").small())
                            .on_disabled_hover_text(if !live {
                                "Start a session to add a session-only block"
                            } else {
                                "This window has no stable app identifier"
                            })
                            .clicked()
                        {
                            quick_action = Some(QuickAction::Rule {
                                target: TargetApp::from_picked(&row.picked, self.desktop_names.map()),
                                mode: RuleMode::Deny,
                                scope: RuleScope::Session,
                            });
                        }
                        if ui
                            .add_enabled(has_identity && !allow_locked, egui::Button::new("Allow").small())
                            .on_disabled_hover_text(if allow_locked {
                                LOCK
                            } else {
                                "This window has no stable app identifier"
                            })
                            .clicked()
                        {
                            quick_action = Some(QuickAction::Rule {
                                target: TargetApp::from_picked(&row.picked, self.desktop_names.map()),
                                mode: RuleMode::Allow,
                                scope: RuleScope::Persistent,
                            });
                        }
                        let lens_enabled = can_lens_session && (has_identity || row.is_visible);
                        if ui
                            .add_enabled(lens_enabled, egui::Button::new("Lens").small())
                            .on_hover_text("Share only this app (App Lens)")
                            .on_disabled_hover_text(lens_disabled_reason(
                                live,
                                picker_ctx.no_video,
                                picker_ctx.cli_lens_locked,
                                portal_lens_active,
                            ))
                            .clicked()
                        {
                            quick_action =
                                Some(QuickAction::Lens(TargetApp::from_picked(&row.picked, self.desktop_names.map())));
                        }
                        if ui
                            .add(egui::Button::new("More…").small())
                            .on_hover_text("Inspect identity or block by title pattern")
                            .clicked()
                        {
                            quick_action = Some(QuickAction::Inspect(TargetApp::from_picked(
                                &row.picked,
                                self.desktop_names.map(),
                            )));
                        }
                    });
                    ui.separator();
                });
            }
        });

        if let Some(action) = quick_action {
            self.execute_quick_action(&mut policy, &state, action);
            panel.refresh_saved_badge();
            ui.ctx().request_repaint();
        }
    }

    fn show_fallback_window(
        &mut self,
        ctx: &egui::Context,
        panel: &mut Panel,
        cli: &CliPrivacy,
        picker_ctx: PickerContext,
        command: &mut PickerCommand,
    ) {
        let mut bounds = ctx.content_rect();
        bounds.min.y += 46.0;
        let mut open = self.fallback_open;
        egui::Window::new("Select application")
            .open(&mut open)
            .collapsible(false)
            .constrain_to(bounds)
            .default_width(470.0)
            .default_height(350.0)
            .max_height((bounds.height() - 50.0).max(160.0))
            .show(ctx, |ui| {
                let mut policy = match panel.policy(cli) {
                    Access::Ready(policy) => policy,
                    Access::Waiting => {
                        ui.label("Waiting for the session privacy policy…");
                        ui.ctx().request_repaint_after(Duration::from_millis(100));
                        return;
                    }
                    Access::Failed => {
                        ui.label("Cannot load privacy preferences. Check opendyv doctor and the launch flags.");
                        if ui.button("Reload").clicked() {
                            panel.reload();
                        }
                        return;
                    }
                };
                let state = policy.state();
                self.render_fallback_body(ui, &mut policy, &state, picker_ctx, command);
                panel.refresh_saved_badge();
            });
        self.fallback_open = open;
    }

    fn render_fallback_body(
        &mut self,
        ui: &mut egui::Ui,
        policy: &mut Policy<'_>,
        state: &PrivacyPolicyState,
        picker_ctx: PickerContext,
        command: &mut PickerCommand,
    ) {
        let fallback = match &self.fallback {
            FallbackLoad::Ready(fallback) => fallback.clone(),
            FallbackLoad::Loading(_) => {
                ui.label("Collecting available Portal App Lens and local applications…");
                ui.ctx().request_repaint_after(Duration::from_millis(100));
                return;
            }
            FallbackLoad::Idle => {
                ui.label("Global click-to-target window picking is unavailable on this compositor.");
                return;
            }
        };
        let sanitized = sanitize_picker_fallback(&fallback);
        ui.colored_label(
            ui.visuals().warn_fg_color,
            "Global click-to-target window picking is unavailable on this compositor.",
        );
        ui.small(&sanitized.reason);
        ui.separator();

        // Option 1: XDG ScreenCast window portal App Lens.
        ui.strong("Option 1 · XDG ScreenCast Portal App Lens (watch-only)");
        let portal = &sanitized.portal_window_lens;
        let status_text = if portal.available {
            "Portal ready"
        } else if portal.activatable {
            "Portal D-Bus activatable"
        } else {
            "Portal unavailable"
        };
        ui.small(format!("{status_text}: {}", portal.note));
        ui.horizontal_wrapped(|ui| {
            let portal_lens_active = policy
                .session()
                .as_ref()
                .and_then(|s| s.provider.lens().load())
                .is_some_and(|l| matches!(l.target(), LensTarget::PortalWindow));
            let can_start = (portal.available || portal.activatable)
                && !portal_lens_active
                && !picker_ctx.no_video
                && !picker_ctx.ghost
                && !picker_ctx.cli_lens_locked;
            let label = if portal_lens_active {
                "Portal App Lens active"
            } else if picker_ctx.active {
                "Switch to Portal App Lens"
            } else {
                "Start Portal App Lens"
            };
            let hover = if picker_ctx.active {
                "Disconnect this session and immediately reconnect through the XDG ScreenCast window chooser (watch-only)"
            } else {
                "Open the XDG ScreenCast window chooser and share only the chosen window watch-only"
            };
            if ui
                .add_enabled(can_start, egui::Button::new(label))
                .on_hover_text(hover)
                .on_disabled_hover_text(if portal_lens_active {
                    "This session is already streaming through the XDG ScreenCast window portal"
                } else if picker_ctx.no_video {
                    "Portal App Lens requires video"
                } else if picker_ctx.ghost {
                    "Portal App Lens is for Wayland desktop sessions, not ghost desktops"
                } else if picker_ctx.cli_lens_locked {
                    "App Lens is locked by a launch flag"
                } else {
                    "No XDG ScreenCast window portal is available on this session"
                })
                .clicked()
            {
                command.start_portal_lens = true;
                self.fallback_open = false;
                self.windows_open = false;
                if picker_ctx.active {
                    self.notice = Some("Switching session to Portal App Lens…".into());
                }
            }
            if ui.button("Copy CLI command").on_hover_text(&portal.command).clicked() {
                ui.ctx().copy_text(portal.command.clone());
                self.notice = Some(format!("Copied `{}`.", portal.command));
            }
        });

        ui.separator();

        // Option 2: Running processes & installed .desktop applications.
        ui.strong(format!("Option 2 · Running processes & installed apps ({})", fallback.apps.len()));
        ui.horizontal_wrapped(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.fallback_search)
                    .hint_text("Search running or installed apps…")
                    .desired_width(220.0),
            );
            if !self.fallback_search.is_empty() && ui.small_button("Clear").clicked() {
                self.fallback_search.clear();
            }
            if ui.small_button("Refresh").clicked() {
                self.fallback = FallbackLoad::Idle;
                self.ensure_fallback_loaded(ui.ctx(), fallback.reason.clone());
            }
        });

        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        } else if let Some(notice) = &self.notice {
            ui.small(notice);
        }

        let live = policy.is_live();
        let allow_locked = PendingWindow::locked(state);
        let filtered: Vec<&FallbackAppEntry> =
            fallback.apps.iter().filter(|entry| fallback_matches_query(entry, &self.fallback_search)).collect();

        if filtered.is_empty() {
            ui.label("No matching applications found.");
            return;
        }

        let mut quick_action: Option<QuickAction> = None;
        egui::ScrollArea::vertical().id_salt("fallback_apps_scroll").auto_shrink([false, false]).show(ui, |ui| {
            for entry in &filtered {
                let target = TargetApp::from_fallback(entry);
                let has_identity = target.primary_match.is_some();
                ui.push_id((&target.display_name, &target.primary_spec), |ui| {
                    ui.horizontal_wrapped(|ui| {
                        paint_monogram(ui, &target.initials, target.badge_color);
                        ui.strong(&target.display_name);
                        let source_tag = entry
                            .sources
                            .iter()
                            .map(|s| match s {
                                FallbackAppSource::RunningProcess => "running",
                                FallbackAppSource::InstalledDesktop => "desktop",
                            })
                            .collect::<Vec<_>>()
                            .join(" · ");
                        ui.small(format!("[{source_tag}]"));
                        if let Some(count) = entry.pid_count
                            && count > 1
                        {
                            ui.small(format!("{count} procs"));
                        }
                    });
                    if let Some(spec) = &target.primary_spec {
                        ui.add(egui::Label::new(egui::RichText::new(spec).monospace().size(11.0)).truncate());
                    }
                    ui.horizontal_wrapped(|ui| {
                        if ui.add_enabled(has_identity, egui::Button::new("Block always").small()).clicked() {
                            quick_action = Some(QuickAction::Rule {
                                target: target.clone(),
                                mode: RuleMode::Deny,
                                scope: RuleScope::Persistent,
                            });
                        }
                        if ui
                            .add_enabled(live && has_identity, egui::Button::new("Block session").small())
                            .on_disabled_hover_text("Start a session to add a session-only block")
                            .clicked()
                        {
                            quick_action = Some(QuickAction::Rule {
                                target: target.clone(),
                                mode: RuleMode::Deny,
                                scope: RuleScope::Session,
                            });
                        }
                        if ui
                            .add_enabled(has_identity && !allow_locked, egui::Button::new("Allow").small())
                            .on_disabled_hover_text(LOCK)
                            .clicked()
                        {
                            quick_action = Some(QuickAction::Rule {
                                target: target.clone(),
                                mode: RuleMode::Allow,
                                scope: RuleScope::Persistent,
                            });
                        }
                        if ui.add(egui::Button::new("More…").small()).clicked() {
                            quick_action = Some(QuickAction::Inspect(target.clone()));
                        }
                    });
                    ui.separator();
                });
            }
        });

        if let Some(action) = quick_action {
            self.execute_quick_action(policy, state, action);
            ui.ctx().request_repaint();
        }
    }

    fn show_confirmation_window(
        &mut self,
        ctx: &egui::Context,
        panel: &mut Panel,
        cli: &CliPrivacy,
        picker_ctx: PickerContext,
    ) {
        let mut bounds = ctx.content_rect();
        bounds.min.y += 46.0;
        let mut keep_open = true;
        egui::Window::new("Target application")
            .open(&mut keep_open)
            .collapsible(false)
            .constrain_to(bounds)
            .default_width(420.0)
            .max_height((bounds.height() - 50.0).max(200.0))
            .show(ctx, |ui| {
                let mut policy = match panel.policy(cli) {
                    Access::Ready(policy) => policy,
                    Access::Waiting => {
                        ui.label("Waiting for the session privacy policy…");
                        ui.ctx().request_repaint_after(Duration::from_millis(100));
                        return;
                    }
                    Access::Failed => {
                        ui.label("Cannot load privacy preferences. Check opendyv doctor and the launch flags.");
                        if ui.button("Reload").clicked() {
                            panel.reload();
                        }
                        return;
                    }
                };
                let state = policy.state();
                let close = self.confirmation_ui(ui, &mut policy, &state, picker_ctx);
                panel.refresh_saved_badge();
                if close {
                    self.confirmation = None;
                }
            });
        if !keep_open {
            self.confirmation = None;
            self.notice = Some("Selection cancelled. No preferences changed.".into());
        }
    }

    fn confirmation_ui(
        &mut self,
        ui: &mut egui::Ui,
        policy: &mut Policy<'_>,
        state: &PrivacyPolicyState,
        picker_ctx: PickerContext,
    ) -> bool {
        let screen_exposed = is_screen_exposed(state, picker_ctx);
        self.sync_screen_exposure(screen_exposed);
        if screen_exposed {
            self.render_exposed_screen_banner(ui, policy, state);
        }
        let show_titles = !screen_exposed || self.show_titles_on_shared;

        let Some(confirm) = self.confirmation.as_mut() else { return true };
        let target = confirm.target.clone();
        let has_identity = target.primary_match.is_some();
        let live = policy.is_live();
        let session = policy.session();
        let allow_locked = PendingWindow::locked(state);
        let portal_lens_active = session
            .as_ref()
            .and_then(|s| s.provider.lens().load())
            .is_some_and(|l| matches!(l.target(), LensTarget::PortalWindow));
        let can_lens = live
            && !picker_ctx.no_video
            && !picker_ctx.cli_lens_locked
            && !portal_lens_active
            && session.as_ref().is_some_and(|s| s.video_enabled && s.window_source.is_some())
            && (has_identity || target.window_id.is_some());

        ui.horizontal_wrapped(|ui| {
            paint_monogram(ui, &target.initials, target.badge_color);
            ui.heading(&target.display_name);
        });
        if let Some(spec) = &target.primary_spec {
            ui.monospace(format!("Target rule: {spec}"));
        } else {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "No stable app identity (app_id, wm_class, executable, or bundle_id) found.",
            );
        }
        for (field, value) in &target.identities {
            ui.small(format!("{field}: {value}"));
        }
        if let Some(title) = &target.title {
            if show_titles {
                ui.add(egui::Label::new(egui::RichText::new(format!("Title (local only): {title}")).small()).wrap());
            } else {
                ui.small("Title hidden while launcher is visible on shared screen");
            }
        }
        if target.is_self {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "This is an opendyv window. Use Automatic Shields -> Hide the launcher to mask it.",
            );
        }
        if let Some(err) = &confirm.error {
            ui.colored_label(ui.visuals().error_fg_color, err);
        }

        ui.separator();
        let mut chosen: Option<ConfirmAction> = None;

        ui.horizontal_wrapped(|ui| {
            let block_always =
                egui::Button::new(egui::RichText::new("Block this app always").strong().color(Color32::WHITE))
                    .fill(Color32::from_rgb(168, 42, 48));
            if ui
                .add_enabled(has_identity, block_always)
                .on_hover_text("Persist a Deny rule to Preferences and hide/block this app immediately")
                .clicked()
            {
                chosen = Some(ConfirmAction::BlockAlways);
            }
            if ui
                .add_enabled(live && has_identity, egui::Button::new("Block this app (this session)"))
                .on_hover_text("Hide and block this app for this session only without editing Preferences")
                .on_disabled_hover_text(if !live {
                    "Only available during an active session"
                } else {
                    "Requires a stable app identifier"
                })
                .clicked()
            {
                chosen = Some(ConfirmAction::BlockSession);
            }
        });

        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(can_lens, egui::Button::new("Share only this app (App Lens)"))
                .on_hover_text("Crop the shared video and confine input to this app only")
                .on_disabled_hover_text(lens_disabled_reason(
                    live,
                    picker_ctx.no_video,
                    picker_ctx.cli_lens_locked,
                    portal_lens_active,
                ))
                .clicked()
            {
                chosen = Some(ConfirmAction::AppLens);
            }
            if ui
                .add_enabled(has_identity && !allow_locked, egui::Button::new("Always allow this app"))
                .on_hover_text("Persist an Allow rule in Preferences (for Allowlist mode)")
                .on_disabled_hover_text(if allow_locked { LOCK } else { "Requires a stable app identifier" })
                .clicked()
            {
                chosen = Some(ConfirmAction::AlwaysAllow);
            }
            if allow_locked {
                ui.small(LOCK);
            }
        });

        ui.separator();
        ui.strong("Block windows with this title pattern");
        ui.small("Use * and ? wildcards (for example, *Private Bank*). Mask labels stay generic.");
        ui.add(
            egui::TextEdit::singleline(&mut confirm.title_glob)
                .password(!show_titles)
                .hint_text("*Sensitive Tab*")
                .desired_width(360.0),
        );
        if !confirm.raw_default_glob.is_empty()
            && confirm.raw_default_glob != confirm.initial_display_glob
            && confirm.title_glob.trim() == confirm.initial_display_glob
        {
            ui.small("Unedited pattern matches this window's exact title characters.");
        }
        ui.add_enabled(has_identity, egui::Checkbox::new(&mut confirm.scope_to_app, "Limit to this app"));
        ui.horizontal_wrapped(|ui| {
            if ui.button("Block title always").clicked() {
                chosen = Some(ConfirmAction::BlockTitle { scope: RuleScope::Persistent });
            }
            if ui
                .add_enabled(live, egui::Button::new("Block title (this session)"))
                .on_disabled_hover_text("Only available during an active session")
                .clicked()
            {
                chosen = Some(ConfirmAction::BlockTitle { scope: RuleScope::Session });
            }
            if ui.button("Cancel").clicked() {
                chosen = Some(ConfirmAction::Cancel);
            }
        });

        let Some(action) = chosen else { return false };
        match action {
            ConfirmAction::Cancel => {
                self.notice = Some("Selection cancelled. No preferences changed.".into());
                true
            }
            ConfirmAction::BlockAlways => {
                let Some(matcher) = target.primary_match.clone() else { return false };
                self.apply_rule_in_confirm(policy, state, &target, matcher, RuleMode::Deny, RuleScope::Persistent)
            }
            ConfirmAction::BlockSession => {
                let Some(matcher) = target.primary_match.clone() else { return false };
                self.apply_rule_in_confirm(policy, state, &target, matcher, RuleMode::Deny, RuleScope::Session)
            }
            ConfirmAction::AlwaysAllow => {
                let Some(matcher) = target.primary_match.clone() else { return false };
                self.apply_rule_in_confirm(policy, state, &target, matcher, RuleMode::Allow, RuleScope::Persistent)
            }
            ConfirmAction::BlockTitle { scope } => {
                let glob = self.confirmation.as_ref().map(Confirmation::effective_title_glob).unwrap_or_default();
                let scope_to_app = self.confirmation.as_ref().is_some_and(|c| c.scope_to_app);
                if glob.is_empty() {
                    if let Some(c) = self.confirmation.as_mut() {
                        c.error = Some("Enter a non-empty title glob pattern.".into());
                    }
                    return false;
                }
                let mut matcher =
                    if scope_to_app { target.primary_match.clone().unwrap_or_default() } else { AppMatch::default() };
                matcher.title_glob = Some(glob);
                self.apply_rule_in_confirm(policy, state, &target, matcher, RuleMode::Deny, scope)
            }
            ConfirmAction::AppLens => match self.activate_lens(policy, &target) {
                Ok(msg) => {
                    self.notice = Some(msg);
                    self.error = None;
                    true
                }
                Err(err) => {
                    if let Some(c) = self.confirmation.as_mut() {
                        c.error = Some(err);
                    }
                    false
                }
            },
        }
    }

    fn apply_rule_in_confirm(
        &mut self,
        policy: &mut Policy<'_>,
        state: &PrivacyPolicyState,
        target: &TargetApp,
        matcher: AppMatch,
        mode: RuleMode,
        scope: RuleScope,
    ) -> bool {
        match apply_app_rule(policy, state, target, matcher, mode, scope) {
            Ok(msg) => {
                self.notice = Some(msg);
                self.error = None;
                true
            }
            Err(err) => {
                if let Some(c) = self.confirmation.as_mut() {
                    c.error = Some(err);
                }
                false
            }
        }
    }

    fn execute_quick_action(&mut self, policy: &mut Policy<'_>, state: &PrivacyPolicyState, action: QuickAction) {
        match action {
            QuickAction::Rule { target, mode, scope } => {
                let Some(matcher) = target.primary_match.clone() else {
                    self.error = Some("This window has no stable app identifier.".into());
                    return;
                };
                match apply_app_rule(policy, state, &target, matcher, mode, scope) {
                    Ok(msg) => {
                        self.notice = Some(msg);
                        self.error = None;
                    }
                    Err(err) => self.error = Some(err),
                }
            }
            QuickAction::Lens(target) => match self.activate_lens(policy, &target) {
                Ok(msg) => {
                    self.notice = Some(msg);
                    self.error = None;
                }
                Err(err) => self.error = Some(err),
            },
            QuickAction::Inspect(target) => {
                self.confirmation = Some(Confirmation::new(target));
                self.error = None;
            }
        }
    }

    fn activate_lens(&self, policy: &Policy<'_>, target: &TargetApp) -> Result<String, String> {
        let session = policy.session().ok_or_else(|| "Start a session before switching into App Lens.".to_owned())?;
        if !session.video_enabled {
            return Err("App Lens requires video (--no-video is set).".into());
        }
        if session.cli_lens_locked {
            return Err("App Lens is locked by a launch flag.".into());
        }
        if session.provider.lens().load().is_some_and(|lens| matches!(lens.target(), LensTarget::PortalWindow)) {
            return Err("Portal App Lens stays active until you disconnect.".into());
        }
        let lens_target = match (&target.primary_match, target.window_id) {
            (Some(matcher), _) => LensTarget::App(matcher.clone()),
            (None, Some(id)) => LensTarget::Window(id),
            (None, None) => return Err("No live window target available for App Lens.".into()),
        };
        let (rect, needs_children) = resolve_live_lens_rect(&session.provider, &session.display, target, &lens_target)?;
        let encoded =
            H264ScreenCapturer::lens_encoded_dimensions(rect, &session.display, session.max_width, session.fps)
                .map_err(|err| format!("Cannot size App Lens frame: {err}"))?;
        let scope = LensScope { target: lens_target, children: needs_children };
        session
            .provider
            .lens()
            .switch_to(scope, rect, encoded)
            .map_err(|err| format!("Cannot activate App Lens: {err}"))?;
        session.wake_windows();
        let mut msg = format!("App Lens active for {}.", target.display_name);
        if let Some(matcher) = &target.primary_match {
            let state = policy.state();
            let probe = opendyv_platform::WindowIdentity {
                app_id: matcher.app_id.as_deref(),
                wm_class: matcher.wm_class.as_deref(),
                wm_instance: None,
                executable: matcher.executable.as_deref(),
                bundle_id: matcher.bundle_id.as_deref(),
                title: None,
            };
            if matches!(
                state.policy().app_decision(&probe, std::time::Instant::now()),
                opendyv_platform::AppDecision::Denied(_)
            ) {
                msg.push_str(" Note: an active Deny rule or preset still masks this app.");
            }
        }
        Ok(msg)
    }

    fn render_exposed_screen_banner(&mut self, ui: &mut egui::Ui, policy: &mut Policy<'_>, state: &PrivacyPolicyState) {
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "Launcher is visible on the shared screen; local window titles are hidden.",
            );
            let mask_self_locked = state.is_locked(&opendyv_platform::PolicyLock::Shield(Shield::MaskSelf));
            if ui
                .add_enabled(!mask_self_locked, egui::Button::new("Hide launcher").small())
                .on_hover_text("Enable Hide the launcher (mask_self) so picker titles never appear in shared video")
                .clicked()
            {
                let edit = ProfileEdit::Policy(PolicyEdit::SetShield(Shield::MaskSelf, true));
                if let Err(err) = policy.apply_one(edit) {
                    self.error = Some(err);
                }
            }
            ui.checkbox(&mut self.show_titles_on_shared, "Show titles");
        });
    }

    fn resolve_snapshot(
        &self,
        session: Option<&LauncherPolicy>,
        ghost: bool,
    ) -> Option<(WindowSource, WindowSnapshot)> {
        if !ghost {
            #[cfg(test)]
            if let Some((source, snap)) = &self.test_snapshot {
                return Some((*source, snap.clone()));
            }
        }
        if let Some(session) = session {
            let source = session.window_source?;
            let snap = session.provider.latest_windows()?;
            if snap.is_failed() {
                return None;
            }
            if ghost || session.is_ghost {
                let max_age = staleness_limit(session.fps).max(Duration::from_millis(750));
                if snap.check_fresh(Instant::now(), max_age).is_err() {
                    return None;
                }
            }
            return Some((source, (*snap).clone()));
        }
        if ghost {
            return None;
        }
        let reading = self.disconnected.as_ref()?.reading()?;
        let source = reading.0?;
        let snap = reading.2?;
        Some((source, snap))
    }

    fn tracking_unavailable_reason(&self, session: Option<&LauncherPolicy>, ghost: bool) -> Option<String> {
        if !ghost {
            #[cfg(test)]
            if self.test_snapshot.is_some() {
                return None;
            }
        }
        if let Some(session) = session {
            if session.window_source.is_none() {
                return Some(if session.is_ghost || ghost {
                    "ghost desktop window tracking is unavailable for this session".into()
                } else {
                    "this compositor does not expose global window geometry or click-to-target selection".into()
                });
            }
            if session.is_ghost || ghost {
                let Some(snap) = session.provider.latest_windows() else {
                    return Some("ghost desktop window tracking is unavailable for this session".into());
                };
                if snap.is_failed() {
                    return Some(
                        "ghost desktop window tracking disconnected or failed; never falling back to host windows"
                            .into(),
                    );
                }
                let max_age = staleness_limit(session.fps).max(Duration::from_millis(750));
                if snap.check_fresh(Instant::now(), max_age).is_err() {
                    return Some("ghost desktop window tracking is stale; waiting for a fresh ghost snapshot".into());
                }
            }
            return None;
        }
        if ghost {
            return Some("Connect the ghost session to view or pick windows inside the ghost desktop.".into());
        }
        let (_, capability, _) = self.disconnected.as_ref()?.reading()?;
        match capability {
            WindowTrackingCapability::Full => None,
            WindowTrackingCapability::IdentityOnly => {
                Some("this compositor does not expose global window geometry".into())
            }
            WindowTrackingCapability::Unavailable { reason } => Some(reason),
        }
    }

    #[cfg(test)]
    pub(crate) fn inject_outcome_for_test(&mut self, outcome: PickOutcome) {
        self.apply_pick_outcome(outcome);
    }
}

enum QuickAction {
    Rule { target: TargetApp, mode: RuleMode, scope: RuleScope },
    Lens(TargetApp),
    Inspect(TargetApp),
}

enum ConfirmAction {
    BlockAlways,
    BlockSession,
    AlwaysAllow,
    BlockTitle { scope: RuleScope },
    AppLens,
    Cancel,
}

fn apply_app_rule(
    policy: &mut Policy<'_>,
    state: &PrivacyPolicyState,
    target: &TargetApp,
    matcher: AppMatch,
    mode: RuleMode,
    scope: RuleScope,
) -> Result<String, String> {
    let saved_ids = policy.saved_app_rule_ids();
    let active_reveals: Vec<opendyv_platform::RevealTarget> = policy
        .session()
        .map(|s| s.provider.reveals(&s.display, s.fps).into_iter().map(|r| r.target).collect())
        .unwrap_or_default();
    match plan_app_rule(state, &saved_ids, &active_reveals, matcher.clone(), mode, scope) {
        RulePlan::AlreadyPresent(msg) => Ok(msg.to_owned()),
        RulePlan::EndedReveals(edits) => {
            for edit in edits {
                policy.apply_one(edit)?;
            }
            Ok(format!("Ended temporary reveal; {} is blocked again.", target.display_name))
        }
        RulePlan::Apply(edits) => {
            for edit in edits {
                policy.apply_one(edit)?;
            }
            let mut msg = match (mode, scope, matcher.title_glob.is_some()) {
                (RuleMode::Deny, RuleScope::Persistent, true) => {
                    format!("Saved title block rule for {}.", target.display_name)
                }
                (RuleMode::Deny, _, true) => {
                    format!("Blocked matching titles for {} for this session.", target.display_name)
                }
                (RuleMode::Deny, RuleScope::Persistent, false) => {
                    format!("Saved block rule for {}.", target.display_name)
                }
                (RuleMode::Deny, _, false) => {
                    format!("Blocked {} for this session.", target.display_name)
                }
                (RuleMode::Allow, _, _) => format!("Saved allow rule for {}.", target.display_name),
            };
            if policy.save_failed() && scope == RuleScope::Persistent {
                msg.push_str(" Save to disk failed; rule is active now and can be retried in Preferences.");
            }
            if mode == RuleMode::Allow
                && let Some(advisory) = allow_advisory(&policy.state(), &matcher)
            {
                msg.push(' ');
                msg.push_str(&advisory);
            }
            Ok(msg)
        }
    }
}

fn is_screen_exposed(state: &PrivacyPolicyState, picker_ctx: PickerContext) -> bool {
    picker_ctx.active
        && !picker_ctx.no_video
        && !picker_ctx.ghost
        && !picker_ctx.curtain_up
        && !state.curtain_active()
        && !state.policy().shields.mask_self
}

fn lens_disabled_reason(live: bool, no_video: bool, cli_lens_locked: bool, portal_lens_active: bool) -> &'static str {
    if !live {
        "Start a session to switch into App Lens"
    } else if no_video {
        "App Lens requires video"
    } else if portal_lens_active {
        "Portal App Lens stays active until you disconnect"
    } else if cli_lens_locked {
        "App Lens is locked by a launch flag"
    } else {
        "Window tracking is unavailable for this session"
    }
}

#[derive(Default)]
struct BadgeCounts {
    visible: usize,
    lensed: usize,
    masked: usize,
    denied: usize,
    pending: usize,
}

fn badge_counts(rows: &[TrackedWindowRow]) -> BadgeCounts {
    let mut counts = BadgeCounts::default();
    for row in rows {
        match row.badge {
            WindowBadge::Visible => counts.visible += 1,
            WindowBadge::Lensed => counts.lensed += 1,
            WindowBadge::Masked => counts.masked += 1,
            WindowBadge::Denied => counts.denied += 1,
            WindowBadge::Pending => counts.pending += 1,
        }
    }
    counts
}

fn paint_monogram(ui: &mut egui::Ui, initials: &str, fill: Color32) {
    let size = vec2(20.0, 20.0);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(4), fill);
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        initials,
        egui::FontId::proportional(10.0),
        Color32::WHITE,
    );
}

fn paint_status_badge(ui: &mut egui::Ui, badge: WindowBadge, detail: &str) {
    let (fill, fg) = badge.colors();
    let frame =
        egui::Frame::NONE.fill(fill).corner_radius(CornerRadius::same(4)).inner_margin(egui::Margin::symmetric(6, 1));
    let response =
        frame.show(ui, |ui| ui.label(egui::RichText::new(badge.label()).color(fg).strong().size(11.0))).response;
    response.on_hover_text(detail);
}

fn canvas_to_desktop(
    canvas: Rect,
    display_size: Vec2,
    display: &opendyv_platform::DisplayInfo,
    pos: Pos2,
) -> (i32, i32) {
    let u = ((pos.x - canvas.min.x) / canvas.width().max(1.0)).clamp(0.0, 1.0);
    let v = ((pos.y - canvas.min.y) / canvas.height().max(1.0)).clamp(0.0, 1.0);
    let max_x = f64::from(display.width.saturating_sub(1));
    let max_y = f64::from(display.height.saturating_sub(1));
    let _ = display_size;
    let x = display.x + (f64::from(u) * f64::from(display.width)).floor().clamp(0.0, max_x) as i32;
    let y = display.y + (f64::from(v) * f64::from(display.height)).floor().clamp(0.0, max_y) as i32;
    (x, y)
}

fn desktop_to_canvas(
    canvas: Rect,
    _display_size: Vec2,
    display: &opendyv_platform::DisplayInfo,
    bounds: opendyv_platform::WindowRect,
) -> Rect {
    let w = display.width.max(1) as f32;
    let h = display.height.max(1) as f32;
    let x0 = ((bounds.x - display.x) as f32 / w).clamp(0.0, 1.0);
    let y0 = ((bounds.y - display.y) as f32 / h).clamp(0.0, 1.0);
    let x1 = ((bounds.x - display.x + bounds.width as i32) as f32 / w).clamp(0.0, 1.0);
    let y1 = ((bounds.y - display.y + bounds.height as i32) as f32 / h).clamp(0.0, 1.0);
    Rect::from_min_max(
        egui::pos2(canvas.min.x + x0 * canvas.width(), canvas.min.y + y0 * canvas.height()),
        egui::pos2(canvas.min.x + x1 * canvas.width(), canvas.min.y + y1 * canvas.height()),
    )
}

#[cfg(test)]
mod tests;
