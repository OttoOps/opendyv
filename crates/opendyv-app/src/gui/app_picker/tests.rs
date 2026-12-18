use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{self, Event, FullOutput, Modifiers, Pos2, Rect, Shape, pos2, vec2};
use opendyv_platform::{
    AppMatch, AppPolicyMode, DesktopCommandExecutor, DisplayInfo, ExecutorConfig, FallbackAppEntry, FallbackAppSource,
    H264ScreenCapturer, InputPrivacy, LensPause, LensScope, LensTarget, NormalizedRect, PickOutcome, PickedWindow,
    PickerCancellation, PickerFallback, PolicyEdit, PortalWindowLensFallback, PrivacyMaskProvider, PrivacyPolicy,
    PrivacyPolicyHandle, PrivacyProfile, RegionKind, RegionMask, RuleMode, RuleScope, SensitiveAppPreset, WindowId,
    WindowInfo, WindowQuery, WindowRect, WindowSnapshot, WindowSnapshotPublisher, WindowSource,
    WindowTrackingCapability, staleness_limit,
};
use opendyv_protocol::parse_dsl_line;

use super::status::{TargetApp, WindowBadge, classify_tracked_windows, row_matches_query};
use super::{AppPicker, PickerCommand, PickerContext};
use crate::gui::preferences::{Access, LOCK, Panel};
use crate::preferences::{CliPrivacy, LauncherMasks, LauncherPolicy, Preferences, ProfileEdit};

const FPS: u32 = 4;
const DISPLAY_W: u32 = 640;
const DISPLAY_H: u32 = 400;

fn test_display() -> DisplayInfo {
    DisplayInfo {
        id: 1,
        name: "TEST-1".into(),
        x: 0,
        y: 0,
        width: DISPLAY_W,
        height: DISPLAY_H,
        scale_factor: 1.0,
        is_primary: true,
    }
}

fn make_window(
    id: u64,
    app_id: Option<&str>,
    wm_class: Option<&str>,
    title: Option<&str>,
    bounds: WindowRect,
) -> WindowInfo {
    WindowInfo {
        id: WindowId(id),
        app_id: app_id.map(str::to_owned),
        wm_class: wm_class.map(str::to_owned),
        title: title.map(str::to_owned),
        bounds,
        z_index: id as u32,
        is_visible: true,
        ..WindowInfo::default()
    }
}

fn make_snapshot(serial: u64, windows: Vec<WindowInfo>, popups_known: bool) -> WindowSnapshot {
    WindowSnapshot::new(
        serial,
        WindowQuery {
            taken_at: Instant::now(),
            capability: WindowTrackingCapability::Full,
            windows,
            shown_workspaces: vec![],
            focus_known: true,
            popups_known,
        },
    )
    .unwrap()
}

/// Continuously publishes fresh snapshots of `state` so `H264ScreenCapturer`'s pre/post capture
/// bracket resolves real selective window masks instead of timing out into a fail-closed curtain.
struct SnapshotFeeder {
    state: Arc<Mutex<(Vec<WindowInfo>, bool)>>,
    publisher: WindowSnapshotPublisher,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl SnapshotFeeder {
    fn start(windows: Vec<WindowInfo>, popups_known: bool) -> Self {
        let publisher = WindowSnapshotPublisher::new();
        let state = Arc::new(Mutex::new((windows.clone(), popups_known)));
        let publish_now = |publisher: &WindowSnapshotPublisher, state: &Mutex<(Vec<WindowInfo>, bool)>| {
            let (windows, popups_known) = state.lock().unwrap().clone();
            publisher.publish_query(WindowQuery {
                taken_at: Instant::now(),
                capability: WindowTrackingCapability::Full,
                windows,
                shown_workspaces: vec![],
                focus_known: true,
                popups_known,
            });
        };
        publish_now(&publisher, &state);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let shared = Arc::clone(&state);
        let pub_clone = publisher.clone();
        let thread = thread::Builder::new()
            .name("test-window-feeder".into())
            .spawn(move || {
                while !flag.load(Ordering::Acquire) {
                    publish_now(&pub_clone, &shared);
                    thread::sleep(Duration::from_millis(5));
                }
            })
            .unwrap();
        Self { state, publisher, stop, thread: Some(thread) }
    }

    fn stop_background(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }

    fn set(&self, windows: Vec<WindowInfo>, popups_known: bool) {
        *self.state.lock().unwrap() = (windows.clone(), popups_known);
        self.publisher.publish_query(WindowQuery {
            taken_at: Instant::now(),
            capability: WindowTrackingCapability::Full,
            windows,
            shown_workspaces: vec![],
            focus_known: true,
            popups_known,
        });
    }
}

impl Drop for SnapshotFeeder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

struct LiveHarness {
    _dir: tempfile::TempDir,
    path: std::path::PathBuf,
    ctx: egui::Context,
    panel: Panel,
    picker: AppPicker,
    cli: CliPrivacy,
    provider: Arc<PrivacyMaskProvider>,
    feeder: SnapshotFeeder,
    capturer: H264ScreenCapturer,
    executor: DesktopCommandExecutor,
    picker_ctx: PickerContext,
}

impl LiveHarness {
    fn new(cli: CliPrivacy, source: WindowSource, windows: Vec<WindowInfo>, is_ghost: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config/preferences.json");
        let saved = Preferences::default();
        saved.save(&path).unwrap();

        let handle = saved.policy_handle(&cli).unwrap();
        let popups_known = matches!(source, WindowSource::X11 | WindowSource::Win32 | WindowSource::CoreGraphics);
        let feeder = SnapshotFeeder::start(windows, popups_known);
        let provider = Arc::new(PrivacyMaskProvider::new(handle).with_windows(feeder.publisher.clone()));
        let display = test_display();
        let session = Arc::new(LauncherPolicy {
            provider: Arc::clone(&provider),
            display: display.clone(),
            fps: FPS,
            max_width: DISPLAY_W,
            video_enabled: true,
            cli_lens_locked: false,
            is_ghost,
            window_source: Some(source),
            window_refresh: None,
        });
        let slot = Arc::new(OnceLock::from(session));
        let masks = Arc::<LauncherMasks>::default();
        let panel = Panel::loaded(path.clone(), &cli, Some(slot), masks);

        let frames = vec![[0x20, 0xCC, 0x40, 0xFF].repeat((DISPLAY_W * DISPLAY_H) as usize); 24];
        let mut capturer = H264ScreenCapturer::from_rgba_frames(display.clone(), frames, DISPLAY_W, FPS).unwrap();
        capturer.set_privacy(Arc::clone(&provider));
        capturer.set_lens(Arc::clone(provider.lens()));

        let executor = DesktopCommandExecutor::new(
            ExecutorConfig {
                dry_run: true,
                display,
                ghost: None,
                force_backend: None,
                privacy: Some(InputPrivacy {
                    provider: Arc::clone(&provider),
                    max_snapshot_age: staleness_limit(FPS),
                    settle: Duration::ZERO,
                }),
            },
            Arc::default(),
        )
        .unwrap();

        let ctx = egui::Context::default();
        ctx.global_style_mut(|style| style.animation_time = 0.0);

        let picker_ctx = PickerContext {
            active: true,
            ghost: is_ghost,
            has_ghost_preview: is_ghost,
            no_video: false,
            curtain_up: false,
            cli_lens_locked: false,
        };

        Self {
            _dir: dir,
            path,
            ctx,
            panel,
            picker: AppPicker::default(),
            cli,
            provider,
            feeder,
            capturer,
            executor,
            picker_ctx,
        }
    }

    fn publish_windows(&mut self, windows: Vec<WindowInfo>, popups_known: bool) {
        self.feeder.set(windows, popups_known);
    }

    fn frame(&mut self, events: Vec<Event>) -> (FullOutput, PickerCommand) {
        let mut cmd = PickerCommand::default();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(600.0, 620.0))),
            events,
            ..Default::default()
        };
        let mut out = self.ctx.run_ui(input, |ui| {
            cmd = self.picker.show(ui.ctx(), &mut self.panel, &self.cli, self.picker_ctx);
        });
        out.textures_delta.clear();
        (out, cmd)
    }

    fn settle(&mut self) -> FullOutput {
        let _ = self.frame(vec![]);
        self.frame(vec![]).0
    }

    fn find_text(&mut self, needle: &str) -> Option<Pos2> {
        self.settle().shapes.iter().find_map(|s| match &s.shape {
            Shape::Text(label) if label.galley.text() == needle => Some(label.visual_bounding_rect().center()),
            _ => None,
        })
    }

    fn has_text_containing(&mut self, needle: &str) -> bool {
        self.settle().shapes.iter().any(|s| match &s.shape {
            Shape::Text(label) => label.galley.text().contains(needle),
            _ => false,
        })
    }

    fn click(&mut self, label: &str) -> PickerCommand {
        let pos = self.find_text(label).unwrap_or_else(|| panic!("missing button/text {label:?}"));
        let pointer = |pressed| {
            vec![
                Event::PointerMoved(pos),
                Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE },
            ]
        };
        let _ = self.frame(pointer(true));
        let (_, cmd) = self.frame(pointer(false));
        let _ = self.frame(vec![]);
        cmd
    }

    fn disk(&self) -> Preferences {
        Preferences::load(&self.path).unwrap().unwrap()
    }
}

#[tokio::test]
async fn confirming_block_always_persists_masks_next_frame_with_idr_and_blocks_input_immediately() {
    let vault =
        make_window(1, Some("org.example.Vault"), None, Some("Vault Secrets"), WindowRect::new(40, 40, 200, 120));
    let editor = make_window(2, Some("org.example.Editor"), None, Some("Notes"), WindowRect::new(300, 40, 200, 120));
    let mut h = LiveHarness::new(CliPrivacy::default(), WindowSource::X11, vec![vault.clone(), editor.clone()], false);

    // Frame 0 (initial IDR) and frame 1 (non-IDR, unmasked).
    let f0 = h.capturer.capture_and_encode_cancellable(Some(&AtomicBool::new(false))).unwrap();
    assert!(f0.is_keyframe);
    let f1 = h.capturer.capture_and_encode_cancellable(Some(&AtomicBool::new(false))).unwrap();
    assert!(!f1.is_keyframe, "baseline frame 1 should be a P-frame");
    assert!(h.provider.health().frame_mask().is_none_or(|m| m.mask.is_empty()));

    // Before blocking, clicking inside Vault succeeds.
    let res = h.executor.execute("before", &parse_dsl_line("click 100,80").unwrap()).await;
    assert!(res.ok, "expected click on unblocked Vault to succeed: {res:?}");

    // Target Vault via picker and confirm "Block this app always".
    h.picker.inject_outcome_for_test(PickOutcome::Picked(PickedWindow::from_window(WindowSource::X11, &vault)));
    h.click("Block this app always");
    assert!(!h.picker.captures_escape(), "confirmation popover closes after applying");

    // 1. Persisted to Preferences with empty deny mask label.
    let disk = h.disk();
    let saved_rules = &disk.profile(&PrivacyProfile::Default).unwrap().app_rules;
    assert_eq!(saved_rules.len(), 1);
    assert_eq!(saved_rules[0].mode, RuleMode::Deny);
    assert_eq!(saved_rules[0].scope, RuleScope::Persistent);
    assert_eq!(saved_rules[0].matcher.app_id.as_deref(), Some("org.example.Vault"));
    assert!(saved_rules[0].label.is_empty(), "deny mask label must stay empty");

    // 2. Subsequent input to Vault is blocked IMMEDIATELY, while Editor remains allowed.
    let blocked = h.executor.execute("vault-click", &parse_dsl_line("click 100,80").unwrap()).await;
    assert!(!blocked.ok);
    assert_eq!(blocked.error.as_deref(), Some("blocked_by_privacy_policy:denied_app"));
    let allowed = h.executor.execute("editor-click", &parse_dsl_line("click 360,80").unwrap()).await;
    assert!(allowed.ok, "unblocked Editor should still accept input: {allowed:?}");

    // 3. The VERY NEXT encoded frame is selectively masked (not fail-closed) AND forced to an IDR!
    let f2 = h.capturer.capture_and_encode_cancellable(Some(&AtomicBool::new(false))).unwrap();
    assert!(f2.is_keyframe, "very next frame after confirming Block always must be an IDR");
    assert_eq!(h.provider.health().fail_closed(), None, "must mask selectively rather than failing closed");
    let frame_mask = h.provider.health().frame_mask().expect("published frame mask");
    assert!(frame_mask.mask.masks(100, 80), "Vault must be masked on the very next frame");
    assert!(!frame_mask.mask.masks(360, 80), "unblocked Editor must remain visible on the next frame");
    assert!(!frame_mask.mask.is_full(), "selective mask must not blank the whole display");

    // 4. Persisted rule carries over to a fresh session loaded from disk.
    let reloaded = Preferences::load(&h.path).unwrap().unwrap().policy_handle(&CliPrivacy::default()).unwrap();
    assert_eq!(reloaded.load().policy().app_rules.len(), 1);
}

#[tokio::test]
async fn block_this_session_protects_immediately_without_persisting_across_sessions() {
    let vault =
        make_window(1, Some("org.example.Vault"), None, Some("Vault Secrets"), WindowRect::new(40, 40, 200, 120));
    let mut h = LiveHarness::new(CliPrivacy::default(), WindowSource::X11, vec![vault.clone()], false);

    let _ = h.capturer.capture_and_encode().unwrap();
    let f1 = h.capturer.capture_and_encode().unwrap();
    assert!(!f1.is_keyframe);

    h.picker.inject_outcome_for_test(PickOutcome::Picked(PickedWindow::from_window(WindowSource::X11, &vault)));
    h.click("Block this app (this session)");

    // Disk preferences untouched!
    assert!(h.disk().profile(&PrivacyProfile::Default).unwrap().app_rules.is_empty());

    // Live session immediately blocks input and masks next frame with IDR.
    let res = h.executor.execute("session-click", &parse_dsl_line("click 100,80").unwrap()).await;
    assert_eq!(res.error.as_deref(), Some("blocked_by_privacy_policy:denied_app"));
    let f2 = h.capturer.capture_and_encode().unwrap();
    assert!(f2.is_keyframe, "session block must also flush an IDR on the very next frame");
    assert_eq!(h.provider.health().fail_closed(), None);
    assert!(!h.provider.health().frame_mask().unwrap().mask.is_empty());

    // Fresh session loaded from disk has zero app rules.
    let next_session = Preferences::load(&h.path).unwrap().unwrap().policy_handle(&CliPrivacy::default()).unwrap();
    assert!(next_session.load().policy().app_rules.is_empty());
}

#[tokio::test]
async fn editable_title_glob_blocks_only_matching_window_and_validates_empty_glob() {
    let bank = make_window(
        1,
        Some("org.example.Browser"),
        None,
        Some("Private Bank - Browser"),
        WindowRect::new(20, 20, 220, 140),
    );
    let docs = make_window(
        2,
        Some("org.example.Browser"),
        None,
        Some("Rust Docs - Browser"),
        WindowRect::new(300, 20, 220, 140),
    );
    let mut h = LiveHarness::new(CliPrivacy::default(), WindowSource::X11, vec![bank.clone(), docs.clone()], false);
    let _ = h.capturer.capture_and_encode().unwrap();
    let _ = h.capturer.capture_and_encode().unwrap();

    h.picker.inject_outcome_for_test(PickOutcome::Picked(PickedWindow::from_window(WindowSource::X11, &bank)));
    // Empty glob rejected without editing preferences.
    h.picker.confirmation.as_mut().unwrap().title_glob = "   ".into();
    h.click("Block title always");
    assert!(h.picker.confirmation.is_some());
    assert!(h.disk().profile(&PrivacyProfile::Default).unwrap().app_rules.is_empty());

    // Narrow glob to *Private Bank* and confirm.
    h.picker.confirmation.as_mut().unwrap().title_glob = "*Private Bank*".into();
    h.click("Block title always");
    assert!(h.picker.confirmation.is_none());

    let saved = &h.disk().profile(&PrivacyProfile::Default).unwrap().app_rules;
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].matcher.app_id.as_deref(), Some("org.example.Browser"));
    assert_eq!(saved[0].matcher.title_glob.as_deref(), Some("*Private Bank*"));
    assert!(saved[0].label.is_empty());

    let bank_click = h.executor.execute("bank", &parse_dsl_line("click 100,80").unwrap()).await;
    assert_eq!(bank_click.error.as_deref(), Some("blocked_by_privacy_policy:denied_app"));
    let docs_click = h.executor.execute("docs", &parse_dsl_line("click 360,80").unwrap()).await;
    assert!(docs_click.ok, "non-matching title tab should remain accessible: {docs_click:?}");

    let next = h.capturer.capture_and_encode().unwrap();
    assert!(next.is_keyframe);
    assert_eq!(h.provider.health().fail_closed(), None);
    let snap = h.provider.latest_windows().unwrap();
    let rows = classify_tracked_windows(
        &snap,
        WindowSource::X11,
        &h.provider.policy().load(),
        h.panel.live_session().as_deref(),
        false,
        &Default::default(),
    );
    assert_eq!(rows[0].badge, WindowBadge::Denied);
    assert_eq!(rows[1].badge, WindowBadge::Visible);
}

#[tokio::test]
async fn always_allow_works_in_allowlist_mode_and_respects_cli_locks() {
    let editor = make_window(1, Some("org.example.Editor"), None, Some("Main"), WindowRect::new(40, 40, 220, 140));
    let mut h = LiveHarness::new(CliPrivacy::default(), WindowSource::X11, vec![editor.clone()], false);
    if let Access::Ready(mut policy) = h.panel.policy(&h.cli) {
        policy.apply_one(ProfileEdit::Policy(PolicyEdit::SetAppPolicyMode(AppPolicyMode::Allowlist))).unwrap();
    } else {
        panic!("expected ready policy");
    }

    let denied = h.executor.execute("before-allow", &parse_dsl_line("click 100,80").unwrap()).await;
    assert!(!denied.ok);

    h.picker.inject_outcome_for_test(PickOutcome::Picked(PickedWindow::from_window(WindowSource::X11, &editor)));
    h.click("Always allow this app");

    let saved = &h.disk().profile(&PrivacyProfile::Default).unwrap().app_rules;
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].mode, RuleMode::Allow);
    assert_eq!(saved[0].matcher.app_id.as_deref(), Some("org.example.Editor"));

    let allowed = h.executor.execute("after-allow", &parse_dsl_line("click 100,80").unwrap()).await;
    assert!(allowed.ok, "Editor should be allowed immediately: {allowed:?}");

    // Now verify CLI lock disables Always allow.
    let cli_locked =
        CliPrivacy { profile: None, restrictions: vec![PolicyEdit::SetAppPolicyMode(AppPolicyMode::Allowlist)] };
    let mut locked_h = LiveHarness::new(cli_locked, WindowSource::X11, vec![editor.clone()], false);
    locked_h.picker.inject_outcome_for_test(PickOutcome::Picked(PickedWindow::from_window(WindowSource::X11, &editor)));
    assert!(locked_h.has_text_containing(LOCK));
    locked_h.click("Always allow this app");
    assert!(locked_h.disk().profile(&PrivacyProfile::Default).unwrap().app_rules.is_empty());
    // Blocking (restriction) still works even under Allowlist CLI lock.
    locked_h.click("Block this app always");
    assert_eq!(locked_h.disk().profile(&PrivacyProfile::Default).unwrap().app_rules.len(), 1);
}

#[tokio::test]
async fn share_only_this_app_activates_live_lens_with_idr_rejects_stale_targets_and_exits() {
    let editor = make_window(1, Some("org.example.Editor"), None, Some("Code"), WindowRect::new(40, 40, 240, 160));
    let other = make_window(2, Some("org.example.Chat"), None, Some("Chat"), WindowRect::new(340, 40, 240, 160));
    let mut h = LiveHarness::new(CliPrivacy::default(), WindowSource::X11, vec![editor.clone(), other.clone()], false);

    let f0 = h.capturer.capture_and_encode().unwrap();
    assert_eq!((f0.width, f0.height), (DISPLAY_W, DISPLAY_H));
    let f1 = h.capturer.capture_and_encode().unwrap();
    assert!(!f1.is_keyframe);

    // Activate live App Lens for Editor via confirmation popover.
    h.picker.inject_outcome_for_test(PickOutcome::Picked(PickedWindow::from_window(WindowSource::X11, &editor)));
    h.click("Share only this app (App Lens)");

    let active_lens = h.provider.lens().load().expect("live App Lens must be active");
    assert_eq!(
        active_lens.target(),
        &LensTarget::App(AppMatch { app_id: Some("org.example.Editor".into()), ..AppMatch::default() })
    );

    // Very next encoded frame crops to Editor with an IDR and zero fail-closed error!
    let f2 = h.capturer.capture_and_encode().unwrap();
    assert!(f2.is_keyframe, "switching into App Lens must emit an IDR");
    assert_eq!(h.provider.health().fail_closed(), None);
    assert_eq!((f2.width, f2.height), (240, 160));

    // Running-windows status badges show Editor as Lensed and Chat as Masked.
    let snap = h.provider.latest_windows().unwrap();
    let rows = classify_tracked_windows(
        &snap,
        WindowSource::X11,
        &h.provider.policy().load(),
        h.panel.live_session().as_deref(),
        false,
        &Default::default(),
    );
    assert_eq!(rows[0].badge, WindowBadge::Lensed);
    assert_eq!(rows[1].badge, WindowBadge::Masked);

    // Input outside lens is refused.
    let outside = h.executor.execute("out", &parse_dsl_line("click 300,200").unwrap()).await;
    assert_eq!(outside.error.as_deref(), Some("blocked_by_privacy_policy:outside_geofence"));
    // Input inside lens succeeds.
    let inside = h.executor.execute("in", &parse_dsl_line("click 50,50").unwrap()).await;
    assert!(inside.ok, "click inside lensed app should succeed: {inside:?}");

    // Exit lens restores full display on next IDR frame.
    h.provider.lens().clear();
    let f3 = h.capturer.capture_and_encode().unwrap();
    assert!(f3.is_keyframe);
    assert_eq!((f3.width, f3.height), (DISPLAY_W, DISPLAY_H));

    // Stale target: if Editor closed before confirmation, activating App Lens refuses cleanly.
    h.publish_windows(vec![other.clone()], true);
    h.picker.inject_outcome_for_test(PickOutcome::Picked(PickedWindow::from_window(WindowSource::X11, &editor)));
    h.click("Share only this app (App Lens)");
    assert!(h.provider.lens().load().is_none(), "stale target must not activate lens");
    assert!(h.picker.confirmation.is_some(), "popover remains open with stale error");
    assert!(h.has_text_containing("no longer open"));
}

#[test]
fn running_windows_list_reports_all_five_badges_filters_and_tracks_open_close() {
    let mut visible =
        make_window(1, Some("org.example.Editor"), None, Some("Draft"), WindowRect::new(10, 10, 100, 100));
    visible.is_focused = true;
    let denied =
        make_window(2, Some("org.keepassxc.KeePassXC"), None, Some("Vault"), WindowRect::new(120, 10, 100, 100));
    let mut self_win = make_window(3, Some("opendyv"), None, Some("opendyv"), WindowRect::new(230, 10, 100, 100));
    self_win.is_self = true;
    let unknown = make_window(4, Some("org.example.NewApp"), None, Some("Fresh"), WindowRect::new(340, 10, 100, 100));
    let covered = make_window(5, Some("org.example.Corner"), None, Some("Corner"), WindowRect::new(500, 300, 100, 80));

    let mut policy = PrivacyPolicy::default();
    policy.presets.insert(SensitiveAppPreset::PasswordManagers);
    policy.shields.mask_self = true;
    policy.shields.mask_unknown_windows = true;
    policy.app_rules.push(opendyv_platform::AppRule {
        enabled: true,
        id: "allow-editor".into(),
        label: String::new(),
        mode: RuleMode::Allow,
        matcher: AppMatch { app_id: Some("org.example.Editor".into()), ..AppMatch::default() },
        scope: RuleScope::Persistent,
    });
    policy.app_rules.push(opendyv_platform::AppRule {
        enabled: true,
        id: "allow-corner".into(),
        label: String::new(),
        mode: RuleMode::Allow,
        matcher: AppMatch { app_id: Some("org.example.Corner".into()), ..AppMatch::default() },
        scope: RuleScope::Persistent,
    });
    policy.regions.push(RegionMask {
        id: "corner-mask".into(),
        label: String::new(),
        kind: RegionKind::Exclude,
        display: None,
        rect: NormalizedRect::new(0.75, 0.70, 0.25, 0.30).unwrap(),
        enabled: true,
        scope: RuleScope::Persistent,
    });

    let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, policy).unwrap();
    let provider = Arc::new(PrivacyMaskProvider::new(handle));
    let session = LauncherPolicy {
        provider: Arc::clone(&provider),
        display: test_display(),
        fps: FPS,
        max_width: DISPLAY_W,
        video_enabled: true,
        cli_lens_locked: false,
        is_ghost: false,
        window_source: Some(WindowSource::X11),
        window_refresh: None,
    };
    let snap = make_snapshot(1, vec![visible.clone(), denied.clone(), self_win, unknown, covered], true);
    let rows = classify_tracked_windows(
        &snap,
        WindowSource::X11,
        &provider.policy().load(),
        Some(&session),
        false,
        &Default::default(),
    );
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0].badge, WindowBadge::Visible);
    assert_eq!(rows[1].badge, WindowBadge::Denied);
    assert_eq!(rows[2].badge, WindowBadge::Masked);
    assert_eq!(rows[3].badge, WindowBadge::Pending);
    assert_eq!(rows[4].badge, WindowBadge::Masked);

    // Search filters by name, id, badge, and title.
    assert!(row_matches_query(&rows[0], "editor", false));
    assert!(row_matches_query(&rows[1], "denied", false));
    assert!(row_matches_query(&rows[0], "draft", true));
    assert!(!row_matches_query(&rows[0], "draft", false));

    // Activating App Lens transitions Editor to Lensed.
    provider
        .lens()
        .show(
            LensScope::from(LensTarget::App(AppMatch {
                app_id: Some("org.example.Editor".into()),
                ..AppMatch::default()
            })),
            visible.bounds,
            opendyv_platform::PictureSize { width: 100, height: 100 },
        )
        .unwrap();
    let lensed_rows = classify_tracked_windows(
        &snap,
        WindowSource::X11,
        &provider.policy().load(),
        Some(&session),
        false,
        &Default::default(),
    );
    assert_eq!(lensed_rows[0].badge, WindowBadge::Lensed);

    // A paused App Lens sends a privacy curtain, so the held window must report Masked (not Lensed)
    // until the lens resumes.
    provider.lens().pause(LensPause::Hidden).unwrap();
    let paused_rows = classify_tracked_windows(
        &snap,
        WindowSource::X11,
        &provider.policy().load(),
        Some(&session),
        false,
        &Default::default(),
    );
    assert_eq!(paused_rows[0].badge, WindowBadge::Masked);
    assert!(paused_rows[0].badge_detail.contains("paused"), "{}", paused_rows[0].badge_detail);
    provider.lens().reshape(visible.bounds, opendyv_platform::PictureSize { width: 100, height: 100 }).unwrap();
    let resumed_rows = classify_tracked_windows(
        &snap,
        WindowSource::X11,
        &provider.policy().load(),
        Some(&session),
        false,
        &Default::default(),
    );
    assert_eq!(resumed_rows[0].badge, WindowBadge::Lensed);

    // Closing windows updates the list immediately.
    let closed_snap = make_snapshot(2, vec![visible], true);
    let after_close = classify_tracked_windows(
        &closed_snap,
        WindowSource::X11,
        &provider.policy().load(),
        Some(&session),
        false,
        &Default::default(),
    );
    assert_eq!(after_close.len(), 1);
}

#[tokio::test]
async fn save_failure_keeps_live_protection_and_cancellation_changes_nothing() {
    let vault = make_window(1, Some("org.example.Vault"), None, Some("Secret"), WindowRect::new(40, 40, 200, 120));
    let mut h = LiveHarness::new(CliPrivacy::default(), WindowSource::X11, vec![vault.clone()], false);
    let _ = h.capturer.capture_and_encode().unwrap();
    let _ = h.capturer.capture_and_encode().unwrap();

    // Cancellation via outcome or Escape leaves zero changes.
    h.picker.inject_outcome_for_test(PickOutcome::Cancelled(PickerCancellation::Escape));
    assert!(h.disk().profile(&PrivacyProfile::Default).unwrap().app_rules.is_empty());

    h.picker.inject_outcome_for_test(PickOutcome::Picked(PickedWindow::from_window(WindowSource::X11, &vault)));
    assert!(h.picker.captures_escape());
    assert!(h.picker.handle_escape());
    assert!(!h.picker.captures_escape());
    assert!(h.disk().profile(&PrivacyProfile::Default).unwrap().app_rules.is_empty());

    // Force a disk save failure by replacing preferences.lock with a directory.
    let lock_path = h.path.with_file_name("preferences.lock");
    std::fs::create_dir(&lock_path).unwrap();
    h.picker.inject_outcome_for_test(PickOutcome::Picked(PickedWindow::from_window(WindowSource::X11, &vault)));
    h.click("Block this app always");

    // Live session STILL blocks input immediately and masks next frame with IDR!
    assert!(h.disk().profile(&PrivacyProfile::Default).unwrap().app_rules.is_empty());
    let res = h.executor.execute("fail-save-click", &parse_dsl_line("click 100,80").unwrap()).await;
    assert_eq!(res.error.as_deref(), Some("blocked_by_privacy_policy:denied_app"));
    let f2 = h.capturer.capture_and_encode().unwrap();
    assert!(f2.is_keyframe);
    assert_eq!(h.provider.health().fail_closed(), None);
    std::fs::remove_dir(lock_path).unwrap();
}

#[test]
fn unsupported_compositor_fallback_offers_portal_lens_and_app_blocking() {
    let mut h = LiveHarness::new(CliPrivacy::default(), WindowSource::X11, vec![], false);
    h.picker_ctx.active = false;
    let fallback = PickerFallback {
        reason: "GNOME Wayland does not expose global window geometry".into(),
        portal_window_lens: PortalWindowLensFallback {
            available: true,
            activatable: false,
            command: "opendyv run --app-lens portal".into(),
            note: "Portal ready".into(),
        },
        apps: vec![FallbackAppEntry {
            name: "KeePassXC".into(),
            app_id: Some("org.keepassxc.KeePassXC".into()),
            wm_class: Some("KeePassXC".into()),
            executable: Some("keepassxc".into()),
            sources: vec![FallbackAppSource::RunningProcess, FallbackAppSource::InstalledDesktop],
            pid_count: Some(1),
        }],
    };
    h.picker.inject_outcome_for_test(PickOutcome::Unsupported(fallback));
    assert!(h.has_text_containing("Option 1 · XDG ScreenCast Portal App Lens"));
    assert!(h.has_text_containing("KeePassXC"));

    // Quick-blocking from fallback persists rule cleanly.
    h.click("Block always");
    let rules = &h.disk().profile(&PrivacyProfile::Default).unwrap().app_rules;
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].matcher.app_id.as_deref(), Some("org.keepassxc.KeePassXC"));

    // Clicking "Start Portal App Lens" emits PickerCommand::start_portal_lens while disconnected.
    let cmd = h.click("Start Portal App Lens");
    assert!(cmd.start_portal_lens);

    // During a live session, the fallback remains usable via "Switch to Portal App Lens".
    h.picker_ctx.active = true;
    h.picker.inject_outcome_for_test(PickOutcome::Unsupported(PickerFallback {
        reason: "GNOME Wayland does not expose global window geometry".into(),
        portal_window_lens: PortalWindowLensFallback {
            available: true,
            activatable: false,
            command: "opendyv run --app-lens portal".into(),
            note: "Portal ready".into(),
        },
        apps: vec![],
    }));
    assert!(h.has_text_containing("Switch to Portal App Lens"));
    let live_cmd = h.click("Switch to Portal App Lens");
    assert!(live_cmd.start_portal_lens);
}

#[test]
fn ghost_preview_targeting_and_exposed_screen_title_hiding_work_safely() {
    let secret_title = "Account \x1b[31m9999\x1b[0m \u{202e}spoof";
    let vault = make_window(1, Some("org.example.Vault"), None, Some(secret_title), WindowRect::new(50, 50, 200, 150));

    // Debug redacts titles; local display strips ANSI and BiDi controls.
    let picked = PickedWindow::from_window(WindowSource::Sway, &vault);
    let target = TargetApp::from_picked(&picked, &Default::default());
    assert!(!format!("{target:?}").contains("9999"));
    assert!(format!("{target:?}").contains("<redacted>"));
    let clean = target.title.as_deref().unwrap();
    assert!(!clean.contains('\x1b') && !clean.contains('\u{202e}'), "{clean:?}");

    // On an unmasked live desktop share (`mask_self = false`), titles stay hidden by default.
    let mut desktop_h = LiveHarness::new(CliPrivacy::default(), WindowSource::X11, vec![vault.clone()], false);
    desktop_h.picker.inject_outcome_for_test(PickOutcome::Picked(PickedWindow::from_window(WindowSource::X11, &vault)));
    assert!(desktop_h.has_text_containing("Title hidden while launcher is visible on shared screen"));
    assert!(!desktop_h.has_text_containing("9999"));
    // Enabling "Show titles" during one exposed session must reset when the session stops or
    // disconnects so a later exposed session never discloses local titles by default.
    desktop_h.click("Show titles");
    assert!(desktop_h.has_text_containing("9999"));
    desktop_h.picker.stop();
    assert!(!desktop_h.has_text_containing("9999"));
    assert!(desktop_h.has_text_containing("Title hidden while launcher is visible on shared screen"));

    // Turning Hide launcher (`mask_self`) on and back off also resets Show titles to hidden.
    desktop_h.click("Show titles");
    assert!(desktop_h.has_text_containing("9999"));
    desktop_h.click("Hide launcher");
    assert!(desktop_h.provider.policy().load().policy().shields.mask_self);
    assert!(desktop_h.has_text_containing("9999"));
    desktop_h
        .provider
        .policy()
        .update(
            PolicyEdit::SetShield(opendyv_platform::Shield::MaskSelf, false),
            opendyv_platform::PolicyOrigin::Session,
        )
        .unwrap();
    assert!(desktop_h.has_text_containing("Title hidden while launcher is visible on shared screen"));
    assert!(!desktop_h.has_text_containing("9999"));

    // Enabling Hide launcher (`mask_self`) makes local titles visible safely.
    desktop_h.click("Hide launcher");
    assert!(desktop_h.provider.policy().load().policy().shields.mask_self);
    assert!(desktop_h.has_text_containing("9999"));

    // On a ghost desktop, host launcher isn't in the ghost stream so sanitized titles show right away,
    // and clicking the ghost preview resolves the ghost window cleanly.
    let mut ghost_h = LiveHarness::new(CliPrivacy::default(), WindowSource::Sway, vec![vault.clone()], true);
    ghost_h.feeder.stop_background();
    ghost_h.picker.start_pick(&ghost_h.ctx, ghost_h.picker_ctx);
    assert!(ghost_h.picker.is_ghost_preview_picking());

    let canvas = Rect::from_min_size(pos2(0.0, 0.0), vec2(640.0, 400.0));
    let click_at = pos2(120.0, 100.0);
    let session = ghost_h.panel.live_session();
    let run_preview = |ghost_h: &mut LiveHarness, events| {
        let input = egui::RawInput { screen_rect: Some(canvas), events, ..Default::default() };
        let mut out = ghost_h.ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
                let (area, painter) = ui.allocate_painter(canvas.size(), egui::Sense::click());
                ghost_h.picker.ghost_preview_overlay(
                    ui,
                    &painter,
                    &area,
                    super::GhostPreviewTarget { canvas: area.rect, display: vec2(DISPLAY_W as f32, DISPLAY_H as f32) },
                    session.as_deref(),
                );
            });
        });
        out.textures_delta.clear();
        out
    };
    let map_frame = run_preview(&mut ghost_h, vec![]);
    let map_texts: Vec<String> = map_frame
        .shapes
        .into_iter()
        .filter_map(|s| match s.shape {
            Shape::Text(t) => Some(t.galley.text().to_owned()),
            _ => None,
        })
        .collect();
    assert!(map_texts.iter().any(|t| t.contains("Vault")), "opaque ghost map must label tracked app: {map_texts:?}");
    assert!(!map_texts.iter().any(|t| t.contains("9999")), "opaque ghost map must never render local titles");
    for pressed in [true, false] {
        run_preview(
            &mut ghost_h,
            vec![
                Event::PointerMoved(click_at),
                Event::PointerButton {
                    pos: click_at,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
    }
    // Ghost preview click must wait for a fresh post-click snapshot before resolving.
    assert!(ghost_h.picker.is_ghost_preview_picking());
    ghost_h.feeder.set(vec![vault.clone()], false);
    run_preview(&mut ghost_h, vec![]);
    assert!(!ghost_h.picker.is_ghost_preview_picking());
    assert!(ghost_h.picker.confirmation.is_some());
    assert!(ghost_h.has_text_containing("9999"));

    // If windows move in the ghost desktop between the frozen preview snapshot and the post-click
    // Sway query, ghost preview targeting must refuse the selection instead of targeting the wrong
    // app.
    let editor = make_window(2, Some("org.example.Editor"), None, Some("Notes"), WindowRect::new(50, 50, 200, 150));
    ghost_h.picker.confirmation = None;
    ghost_h.picker.start_pick(&ghost_h.ctx, ghost_h.picker_ctx);
    assert!(ghost_h.picker.is_ghost_preview_picking());
    // Frame 1 locks the displayed snapshot containing `vault` at (50, 50, 200, 150).
    run_preview(&mut ghost_h, vec![]);
    // Click lands while the pre-click cached snapshot STILL shows `vault`; then the post-click
    // Sway query reports that `editor` has replaced `vault` under the pointer.
    for pressed in [true, false] {
        run_preview(
            &mut ghost_h,
            vec![
                Event::PointerMoved(click_at),
                Event::PointerButton {
                    pos: click_at,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
    }
    assert!(ghost_h.picker.is_ghost_preview_picking(), "must wait for post-click Sway snapshot");
    ghost_h.feeder.set(vec![editor], false);
    run_preview(&mut ghost_h, vec![]);
    assert!(!ghost_h.picker.is_ghost_preview_picking());
    assert!(ghost_h.picker.confirmation.is_none(), "drifted ghost click must not open confirmation for wrong app");
    assert!(
        ghost_h.picker.error.as_deref().is_some_and(|e| e.contains("changed")),
        "expected drift refusal error, got {:?}",
        ghost_h.picker.error
    );
    assert!(ghost_h.disk().profile(&PrivacyProfile::Default).unwrap().app_rules.is_empty());
}

#[test]
fn both_entry_points_preferences_and_launcher_toolbar_open_running_windows_and_picker() {
    let vault = make_window(1, Some("org.example.Vault"), None, Some("Secret"), WindowRect::new(40, 40, 200, 120));
    let mut h = LiveHarness::new(CliPrivacy::default(), WindowSource::X11, vec![vault], true);

    // 1. Launcher toolbar entry point: clicking "Windows" opens the live Running windows window.
    let run_toolbar = |h: &mut LiveHarness, events| {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(560.0, 400.0))),
            events,
            ..Default::default()
        };
        let mut out = h.ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| h.picker.toolbar(ui, &mut h.panel, h.picker_ctx));
        });
        out.textures_delta.clear();
        out
    };
    let _ = run_toolbar(&mut h, vec![]);
    let win_btn = run_toolbar(&mut h, vec![])
        .shapes
        .into_iter()
        .find_map(|s| match s.shape {
            Shape::Text(label) if label.galley.text() == "Windows" => Some(label.visual_bounding_rect().center()),
            _ => None,
        })
        .expect("Windows button in launcher toolbar");
    for pressed in [true, false] {
        run_toolbar(
            &mut h,
            vec![
                Event::PointerMoved(win_btn),
                Event::PointerButton {
                    pos: win_btn,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
    }
    assert!(h.picker.windows_open);
    assert!(h.has_text_containing("Vault"));

    // 2. Preferences -> Applications entry point: exposes "Pick window" and "Running windows".
    h.picker.windows_open = false;
    h.panel.open = true;
    let run_prefs = |h: &mut LiveHarness, events| {
        let mut actions = crate::gui::preferences::PreferencesAction::default();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(600.0, 620.0))),
            events,
            ..Default::default()
        };
        let mut out = h.ctx.run_ui(input, |ui| {
            actions = h.panel.show(ui.ctx(), &h.cli);
        });
        out.textures_delta.clear();
        (out, actions)
    };
    let _ = run_prefs(&mut h, vec![]);
    let apps_tab = run_prefs(&mut h, vec![])
        .0
        .shapes
        .into_iter()
        .find_map(|s| match s.shape {
            Shape::Text(label) if label.galley.text() == "Applications" => Some(label.visual_bounding_rect().center()),
            _ => None,
        })
        .expect("Applications tab");
    for pressed in [true, false] {
        run_prefs(
            &mut h,
            vec![
                Event::PointerMoved(apps_tab),
                Event::PointerButton {
                    pos: apps_tab,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
    }
    let _ = run_prefs(&mut h, vec![]);
    let pick_btn = run_prefs(&mut h, vec![])
        .0
        .shapes
        .into_iter()
        .find_map(|s| match s.shape {
            Shape::Text(label) if label.galley.text() == "Pick window" => Some(label.visual_bounding_rect().center()),
            _ => None,
        })
        .expect("Pick window button in Preferences -> Applications");
    let mut triggered_pick = false;
    for pressed in [true, false] {
        let (_, actions) = run_prefs(
            &mut h,
            vec![
                Event::PointerMoved(pick_btn),
                Event::PointerButton {
                    pos: pick_btn,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
        triggered_pick |= actions.pick_window;
    }
    assert!(triggered_pick, "Preferences -> Applications must trigger Pick window");
}

#[tokio::test]
async fn raw_title_matching_preserves_whitespace_nbsp_bidi_and_control_chars_without_broadening() {
    let repeated_raw = "Private  Bank";
    let single_space = "Private Bank";
    let nbsp_raw = "Account\u{00A0}9999";
    let normal_space = "Account 9999";
    let bidi_ansi_raw = "Vault \x1b[31m7777\x1b[0m \u{202e}spoof";

    let w_repeated =
        make_window(1, Some("org.example.Browser"), None, Some(repeated_raw), WindowRect::new(20, 20, 120, 100));
    let w_single =
        make_window(2, Some("org.example.Browser"), None, Some(single_space), WindowRect::new(160, 20, 120, 100));
    let w_nbsp = make_window(3, Some("org.example.Browser"), None, Some(nbsp_raw), WindowRect::new(300, 20, 120, 100));
    let w_normal =
        make_window(4, Some("org.example.Browser"), None, Some(normal_space), WindowRect::new(440, 20, 120, 100));
    let w_bidi =
        make_window(5, Some("org.example.Browser"), None, Some(bidi_ansi_raw), WindowRect::new(20, 160, 140, 100));

    let mut h = LiveHarness::new(
        CliPrivacy::default(),
        WindowSource::X11,
        vec![w_repeated.clone(), w_single.clone(), w_nbsp.clone(), w_normal.clone(), w_bidi.clone()],
        true,
    );
    let _ = h.capturer.capture_and_encode().unwrap();
    let _ = h.capturer.capture_and_encode().unwrap();

    // 1. ANSI + BiDi control title selected via Running windows -> More…:
    //    - Debug redacts both title and raw_title.
    //    - UI never renders raw ESC or BiDi override characters.
    //    - Confirming unedited Block title always blocks the raw window in both capture and input.
    let bidi_picked = PickedWindow::from_window(WindowSource::X11, &w_bidi);
    let bidi_target = TargetApp::from_picked(&bidi_picked, &Default::default());
    let dbg = format!("{bidi_target:?}");
    assert!(!dbg.contains("7777") && !dbg.contains('\x1b') && !dbg.contains('\u{202e}'), "{dbg}");

    h.picker.windows_open = true;
    h.picker.search = "7777".into();
    h.click("More…");
    let rendered = h.frame(vec![]).0;
    for shape in rendered.shapes {
        if let Shape::Text(label) = shape.shape {
            let text = label.galley.text();
            assert!(!text.contains('\x1b') && !text.contains('\u{202e}'), "unsafe control rendered in UI: {text:?}");
        }
    }
    h.click("Block title always");

    let f_bidi = h.capturer.capture_and_encode().unwrap();
    assert!(f_bidi.is_keyframe);
    let mask_bidi = h.provider.health().frame_mask().unwrap();
    assert!(mask_bidi.mask.masks(60, 200), "BiDi/ANSI raw title window must be masked");
    let r_bidi = h.executor.execute("bidi", &parse_dsl_line("click 60,200").unwrap()).await;
    assert_eq!(r_bidi.error.as_deref(), Some("blocked_by_privacy_policy:denied_app"));

    // Reloading preferences from disk must still block the original raw tracked ANSI/BiDi title.
    let reloaded = Preferences::load(&h.path).unwrap().unwrap().policy_handle(&CliPrivacy::default()).unwrap();
    assert!(
        reloaded.load().policy().app_decision(&w_bidi.identity(), Instant::now()).is_protected(),
        "reloaded persisted rule must block the original raw ANSI/BiDi title"
    );

    // Offline Preferences rule listing AND rule editor must sanitize the persisted raw title glob
    // when displayed/edited, while preserving the raw matching glob if saved without editing.
    let mut offline_panel = Panel::loaded(h.path.clone(), &h.cli, None, Arc::<LauncherMasks>::default());
    let offline_ctx = egui::Context::default();
    let run_prefs = |panel: &mut Panel, events| {
        let mut out = offline_ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(600.0, 1200.0))),
                events,
                ..Default::default()
            },
            |ui| {
                panel.show_unbounded(ui, &h.cli);
            },
        );
        out.textures_delta.clear();
        out
    };
    let click_prefs_text = |panel: &mut Panel, needle: &str| {
        let _ = run_prefs(panel, vec![]);
        let out = run_prefs(panel, vec![]);
        let pos = out
            .shapes
            .into_iter()
            .find_map(|s| match s.shape {
                Shape::Text(label) if label.galley.text() == needle => Some(label.visual_bounding_rect().center()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected `{needle}` in Preferences"));
        for pressed in [true, false] {
            let _ = run_prefs(
                panel,
                vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::NONE,
                    },
                ],
            );
        }
    };
    click_prefs_text(&mut offline_panel, "Applications");
    let list_out = run_prefs(&mut offline_panel, vec![]);
    let mut saw_sanitized_title_glob = false;
    for shape in list_out.shapes {
        if let Shape::Text(label) = shape.shape {
            let text = label.galley.text();
            assert!(
                !text.contains('\x1b') && !text.contains('\u{202e}'),
                "unsafe control in Preferences list: {text:?}"
            );
            if text.starts_with("Title glob = ") && text.contains("Vault") {
                saw_sanitized_title_glob = true;
            }
        }
    }
    assert!(saw_sanitized_title_glob, "expected sanitized offline Title glob row in Preferences");
    click_prefs_text(&mut offline_panel, "Edit");
    let edit_out = run_prefs(&mut offline_panel, vec![]);
    for shape in edit_out.shapes {
        if let Shape::Text(label) = shape.shape {
            let text = label.galley.text();
            assert!(
                !text.contains('\x1b') && !text.contains('\u{202e}'),
                "unsafe control in Preferences edit: {text:?}"
            );
        }
    }
    click_prefs_text(&mut offline_panel, "Save rule");
    let reloaded_after_edit =
        Preferences::load(&h.path).unwrap().unwrap().policy_handle(&CliPrivacy::default()).unwrap();
    assert!(
        reloaded_after_edit.load().policy().app_decision(&w_bidi.identity(), Instant::now()).is_protected(),
        "saving an unedited title rule in Preferences must preserve raw ANSI/BiDi matching"
    );
    h.panel.open = false;

    // 2. Repeated spaces via Pick window -> unedited Block title always matches "Private  Bank"
    //    and does NOT broaden to "Private Bank".
    h.picker.inject_outcome_for_test(PickOutcome::Picked(PickedWindow::from_window(WindowSource::X11, &w_repeated)));
    h.click("Block title always");

    let f_rep = h.capturer.capture_and_encode().unwrap();
    assert!(f_rep.is_keyframe);
    let mask_rep = h.provider.health().frame_mask().unwrap();
    assert!(mask_rep.mask.masks(60, 60), "repeated-space window must be masked");
    assert!(!mask_rep.mask.masks(200, 60), "single-space sibling must NOT be broadened");
    let r_rep = h.executor.execute("rep", &parse_dsl_line("click 60,60").unwrap()).await;
    assert_eq!(r_rep.error.as_deref(), Some("blocked_by_privacy_policy:denied_app"));
    let r_single = h.executor.execute("single", &parse_dsl_line("click 200,60").unwrap()).await;
    assert!(r_single.ok, "single-space sibling must stay controllable: {:?}", r_single.error);

    // 3. NBSP via Pick window -> unedited Block title (this session) matches NBSP and does NOT
    //    broaden to ASCII space.
    h.picker.inject_outcome_for_test(PickOutcome::Picked(PickedWindow::from_window(WindowSource::X11, &w_nbsp)));
    h.click("Block title (this session)");

    let f_nbsp = h.capturer.capture_and_encode().unwrap();
    assert!(f_nbsp.is_keyframe);
    let mask_nbsp = h.provider.health().frame_mask().unwrap();
    assert!(mask_nbsp.mask.masks(340, 60), "NBSP window must be masked");
    assert!(!mask_nbsp.mask.masks(480, 60), "ASCII-space sibling must NOT be broadened");
    let r_nbsp = h.executor.execute("nbsp", &parse_dsl_line("click 340,60").unwrap()).await;
    assert_eq!(r_nbsp.error.as_deref(), Some("blocked_by_privacy_policy:denied_app"));
    let r_normal = h.executor.execute("normal", &parse_dsl_line("click 480,60").unwrap()).await;
    assert!(r_normal.ok, "ASCII-space sibling must stay controllable: {:?}", r_normal.error);

    // 3b. Leading/trailing NBSP must NOT be trimmed in the raw default glob (avoid broadening).
    let edge_nbsp_win = make_window(
        6,
        Some("org.example.Browser"),
        None,
        Some("\u{00A0}EdgeSecret\u{00A0}"),
        WindowRect::new(200, 160, 120, 100),
    );
    let plain_edge_win =
        make_window(7, Some("org.example.Browser"), None, Some("EdgeSecret"), WindowRect::new(340, 160, 120, 100));
    h.picker.inject_outcome_for_test(PickOutcome::Picked(PickedWindow::from_window(WindowSource::X11, &edge_nbsp_win)));
    h.click("Block title (this session)");
    let state_after_edge = h.provider.policy().load();
    assert!(
        state_after_edge.policy().app_decision(&edge_nbsp_win.identity(), Instant::now()).is_protected(),
        "leading/trailing NBSP title must be protected by its unedited raw default glob"
    );
    assert!(
        !state_after_edge.policy().app_decision(&plain_edge_win.identity(), Instant::now()).is_protected(),
        "trimmed plain title must NOT be broadened by a leading/trailing NBSP title glob"
    );

    // 4. Explicitly editing the title glob in Confirmation must apply the user's edited pattern
    //    rather than forcing the raw default.
    h.picker.windows_open = false;
    h.picker.inject_outcome_for_test(PickOutcome::Picked(PickedWindow::from_window(WindowSource::X11, &w_bidi)));
    h.picker.confirmation.as_mut().unwrap().title_glob = "*custom-override*".into();
    h.click("Block title (this session)");
    assert!(
        h.provider
            .policy()
            .load()
            .policy()
            .app_rules
            .iter()
            .any(|r| r.matcher.title_glob.as_deref() == Some("*custom-override*")),
        "explicitly edited title glob must take effect verbatim"
    );
}

#[tokio::test]
async fn reblocking_revealed_deny_rule_ends_matching_reveal_preserves_unrelated_and_protects_immediately() {
    use opendyv_platform::{AppRule, RevealFor, RevealTarget};

    let vault = make_window(1, Some("org.example.Vault"), None, Some("Secrets"), WindowRect::new(40, 40, 200, 120));
    let chat = make_window(2, Some("org.example.Chat"), None, Some("Team Chat"), WindowRect::new(300, 40, 200, 120));
    let mut h = LiveHarness::new(CliPrivacy::default(), WindowSource::X11, vec![vault.clone(), chat.clone()], true);

    // Persist two enabled Deny rules: `vault` and `chat`.
    let add_rule = |h: &mut LiveHarness, id: &str, app_id: &str| {
        let mut policy = match h.panel.policy(&h.cli) {
            Access::Ready(p) => p,
            _ => panic!("policy ready"),
        };
        policy
            .apply_one(ProfileEdit::Policy(PolicyEdit::AddAppRule(AppRule {
                enabled: true,
                id: id.into(),
                label: String::new(),
                mode: RuleMode::Deny,
                matcher: AppMatch { app_id: Some(app_id.into()), ..AppMatch::default() },
                scope: RuleScope::Persistent,
            })))
            .unwrap();
    };
    add_rule(&mut h, "vault", "org.example.Vault");
    add_rule(&mut h, "chat", "org.example.Chat");
    let _ = h.capturer.capture_and_encode().unwrap();
    let _ = h.capturer.capture_and_encode().unwrap();

    // Reveal BOTH rules for 60 seconds.
    let vault_target = RevealTarget::AppRule("vault".into());
    let chat_target = RevealTarget::AppRule("chat".into());
    h.provider.reveal(vault_target.clone(), RevealFor::Seconds60).unwrap();
    h.provider.reveal(chat_target.clone(), RevealFor::Seconds60).unwrap();
    let _ = h.capturer.capture_and_encode().unwrap();
    assert!(h.executor.execute("rev-vault", &parse_dsl_line("click 100,80").unwrap()).await.ok);
    assert!(h.executor.execute("rev-chat", &parse_dsl_line("click 360,80").unwrap()).await.ok);

    // 1. Clicking "Block always" on Vault in Running windows ends Vault's reveal immediately,
    //    preserves Chat's reveal, masks Vault on the very next IDR frame, and blocks Vault input.
    h.picker.windows_open = true;
    h.picker.search = "Vault".into();
    h.click("Block always");

    let active_reveals: Vec<RevealTarget> =
        h.provider.reveals(&test_display(), FPS).into_iter().map(|r| r.target).collect();
    assert!(!active_reveals.contains(&vault_target), "Block always must end Vault reveal immediately");
    assert!(active_reveals.contains(&chat_target), "unrelated Chat reveal must be preserved");
    let f1 = h.capturer.capture_and_encode().unwrap();
    assert!(f1.is_keyframe, "ending reveal via Block always must force an IDR");
    let m1 = h.provider.health().frame_mask().unwrap();
    assert!(m1.mask.masks(100, 80), "Vault must be masked immediately");
    assert!(!m1.mask.masks(360, 80), "Chat must remain revealed");
    let r_v1 = h.executor.execute("blk-vault-1", &parse_dsl_line("click 100,80").unwrap()).await;
    assert_eq!(r_v1.error.as_deref(), Some("blocked_by_privacy_policy:denied_app"));
    assert!(h.executor.execute("ok-chat-1", &parse_dsl_line("click 360,80").unwrap()).await.ok);

    // 2. Re-reveal Vault for 60s and click "Block session": must ALSO end Vault's reveal
    //    immediately without duplicating disk rules, preserve Chat's reveal, mask next frame with
    //    IDR, and block input.
    let saved_before = h.disk().profile(&PrivacyProfile::Default).unwrap().app_rules.len();
    h.provider.reveal(vault_target.clone(), RevealFor::Seconds60).unwrap();
    let _ = h.capturer.capture_and_encode().unwrap();
    assert!(h.executor.execute("rev-vault-2", &parse_dsl_line("click 100,80").unwrap()).await.ok);

    h.click("Block session");
    let active_reveals: Vec<RevealTarget> =
        h.provider.reveals(&test_display(), FPS).into_iter().map(|r| r.target).collect();
    assert!(!active_reveals.contains(&vault_target), "Block session must end Vault reveal immediately");
    assert!(active_reveals.contains(&chat_target), "unrelated Chat reveal must stay active");
    assert_eq!(h.disk().profile(&PrivacyProfile::Default).unwrap().app_rules.len(), saved_before);
    let f2 = h.capturer.capture_and_encode().unwrap();
    assert!(f2.is_keyframe, "ending reveal via Block session must force an IDR");
    let m2 = h.provider.health().frame_mask().unwrap();
    assert!(m2.mask.masks(100, 80));
    assert!(!m2.mask.masks(360, 80));
    let r_v2 = h.executor.execute("blk-vault-2", &parse_dsl_line("click 100,80").unwrap()).await;
    assert_eq!(r_v2.error.as_deref(), Some("blocked_by_privacy_policy:denied_app"));
    assert!(h.executor.execute("ok-chat-2", &parse_dsl_line("click 360,80").unwrap()).await.ok);
}

#[test]
fn ghost_app_picker_never_queries_host_or_falls_back_on_missing_stale_or_disconnected_tracking() {
    use super::{FallbackLoad, GhostPreviewTarget, PickWorker};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config/preferences.json");
    Preferences::default().save(&path).unwrap();
    let cli = CliPrivacy::default();
    let masks = Arc::new(LauncherMasks::default());
    let mut panel = Panel::loaded(path.clone(), &cli, None, Arc::clone(&masks));
    let ctx = egui::Context::default();
    let mut picker = AppPicker { windows_open: true, ..Default::default() };

    // 1. Disconnected in ghost mode: poll() must NEVER spawn a host DisconnectedMonitor or fallback.
    picker.poll(&ctx, None, false, true);
    assert!(picker.disconnected.is_none(), "ghost mode must never start host DisconnectedMonitor");
    assert!(matches!(picker.fallback, FallbackLoad::Idle), "ghost mode must never start host /proc fallback");
    assert!(picker.resolve_snapshot(None, true).is_none());
    let reason = picker.tracking_unavailable_reason(None, true).unwrap();
    assert!(reason.contains("ghost"), "{reason}");

    let picker_ctx = PickerContext {
        ghost: true,
        active: false,
        no_video: false,
        curtain_up: false,
        cli_lens_locked: false,
        has_ghost_preview: true,
    };
    let render_windows = |ctx: &egui::Context, picker: &mut AppPicker, panel: &mut Panel, pctx: PickerContext| {
        let mut texts = Vec::new();
        fn collect(shape: &Shape, out: &mut Vec<String>) {
            match shape {
                Shape::Text(t) => out.push(t.galley.text().to_owned()),
                Shape::Vec(items) => items.iter().for_each(|s| collect(s, out)),
                _ => {}
            }
        }
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                picker.show(ui.ctx(), panel, &cli, pctx);
            });
            out.textures_delta.clear();
            texts.clear();
            for clipped in &out.shapes {
                collect(&clipped.shape, &mut texts);
            }
        }
        texts
    };
    let texts = render_windows(&ctx, &mut picker, &mut panel, picker_ctx);
    assert!(
        texts.iter().any(|t| t.contains("Ghost window tracking unavailable")),
        "disconnected ghost picker must show unavailable notice, got {texts:?}"
    );
    assert!(matches!(picker.fallback, FallbackLoad::Idle), "rendering ghost picker must never trigger host fallback");

    // 2. Live ghost session with failed or stale tracking: resolve_snapshot returns None,
    //    Running windows shows unavailable notice (no host fallback), and ghost_preview_overlay
    //    fails closed instead of hanging in Aligning.
    let publisher = WindowSnapshotPublisher::new();
    publisher.publish_failure(Instant::now(), "ghost sway IPC disconnected");
    let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, PrivacyPolicy::default()).unwrap();
    let provider =
        Arc::new(PrivacyMaskProvider::new(handle).with_windows(publisher.clone()).with_ghost_isolation(None));
    let session = Arc::new(LauncherPolicy {
        provider: Arc::clone(&provider),
        window_source: Some(WindowSource::Sway),
        fps: FPS,
        max_width: DISPLAY_W,
        video_enabled: true,
        cli_lens_locked: false,
        is_ghost: true,
        window_refresh: None,
        display: test_display(),
    });
    let slot = Arc::new(OnceLock::from(Arc::clone(&session)));
    let mut live_panel = Panel::loaded(path, &cli, Some(slot), masks);

    picker.poll(&ctx, Some(&session), true, true);
    assert!(picker.disconnected.is_none());
    assert!(picker.resolve_snapshot(Some(&session), true).is_none());
    let fail_reason = picker.tracking_unavailable_reason(Some(&session), true).unwrap();
    assert!(fail_reason.contains("disconnected") || fail_reason.contains("failed"), "{fail_reason}");
    let texts = render_windows(&ctx, &mut picker, &mut live_panel, PickerContext { active: true, ..picker_ctx });
    assert!(texts.iter().any(|t| t.contains("Ghost window tracking unavailable")));
    assert!(matches!(picker.fallback, FallbackLoad::Idle));

    // Ghost preview overlay on failed snapshot fails closed immediately.
    picker.start_pick(&ctx, PickerContext { active: true, ..picker_ctx });
    assert!(matches!(picker.worker, PickWorker::GhostPreview { .. }));
    let mut overlay_out = ctx.run_ui(
        egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(640.0, 400.0))), ..Default::default() },
        |ui| {
            let (area, painter) = ui.allocate_painter(vec2(640.0, 400.0), egui::Sense::click());
            let target = GhostPreviewTarget { canvas: area.rect, display: vec2(640.0, 400.0) };
            picker.ghost_preview_overlay(ui, &painter, &area, target, Some(&session));
        },
    );
    overlay_out.textures_delta.clear();
    assert!(matches!(picker.worker, PickWorker::Idle), "failed ghost snapshot must exit pick mode immediately");
    assert!(picker.error.as_deref().is_some_and(|e| e.contains("disconnected") || e.contains("failed")));

    // Stale ghost snapshot also fails closed without host fallback.
    publisher.publish_query(WindowQuery {
        taken_at: Instant::now() - Duration::from_secs(10),
        capability: WindowTrackingCapability::Full,
        windows: vec![make_window(1, Some("org.ghost.Editor"), None, Some("Ghost"), WindowRect::new(0, 0, 320, 400))],
        shown_workspaces: vec![],
        focus_known: true,
        popups_known: false,
    });
    assert!(picker.resolve_snapshot(Some(&session), true).is_none(), "stale ghost snapshot must be rejected");
    let stale_reason = picker.tracking_unavailable_reason(Some(&session), true).unwrap();
    assert!(stale_reason.contains("stale"), "{stale_reason}");
    assert!(matches!(picker.fallback, FallbackLoad::Idle));
}
