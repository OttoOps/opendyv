use super::*;
use crate::capture::H264ScreenCapturer;
use crate::input::{DesktopCommandExecutor, InputBackendKind};
use crate::lens::{LensScope, LensSlot, LensTarget};
use crate::privacy::{
    AppMatch, AppPolicyMode, AppRule, MaskStyle, NormalizedRect, PolicyEdit, PolicyOrigin, PrivacyMaskProvider,
    PrivacyPolicy, PrivacyPolicyHandle, PrivacyProfile, RegionKind, RegionMask, RuleMode, RuleScope,
};
use crate::window_tracking::{
    ShownWorkspace, WindowId, WindowInfo, WindowQuery, WindowRect, WindowSnapshotPublisher, WindowTracker,
    WindowTrackingCapability,
};
use crate::{BlockReason, FOCUS_SETTLE};
use opendyv_protocol::{CommandBody, CommandKind, parse_dsl_line};
use serde_json::json;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const FPS: u32 = 4;
const SIZE: (usize, usize) = (640, 400);
const MAGENTA: [u8; 4] = [255, 0, 255, 255];
const BLUE: [u8; 4] = [0, 120, 255, 255];
const SWAY_MAGIC: &[u8; 6] = b"i3-ipc";
const SWAY_HEADER_LEN: usize = 14;
const SWAY_GET_WORKSPACES: u32 = 1;
const SWAY_GET_TREE: u32 = 4;

fn ghost_display() -> DisplayInfo {
    DisplayInfo {
        id: 1,
        name: "HEADLESS-1".into(),
        x: 0,
        y: 0,
        width: SIZE.0 as u32,
        height: SIZE.1 as u32,
        scale_factor: 1.0,
        is_primary: true,
    }
}

fn sway_frame(kind: u32, body: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(SWAY_HEADER_LEN + body.len());
    bytes.extend_from_slice(SWAY_MAGIC);
    bytes.extend_from_slice(&(body.len() as u32).to_ne_bytes());
    bytes.extend_from_slice(&kind.to_ne_bytes());
    bytes.extend_from_slice(body);
    bytes
}

fn sway_tree_json(app_id: &str, title: &str, id: u64, x: i64, y: i64, w: i64, h: i64) -> serde_json::Value {
    json!({
        "id": 1,
        "type": "root",
        "name": "root",
        "rect": { "x": 0, "y": 0, "width": 640, "height": 400 },
        "nodes": [{
            "id": 2,
            "type": "output",
            "name": "HEADLESS-1",
            "rect": { "x": 0, "y": 0, "width": 640, "height": 400 },
            "nodes": [{
                "id": 3,
                "type": "workspace",
                "name": "1",
                "layout": "splith",
                "rect": { "x": 0, "y": 0, "width": 640, "height": 400 },
                "nodes": [{
                    "id": id,
                    "type": "con",
                    "shell": "xdg_shell",
                    "name": title,
                    "app_id": app_id,
                    "pid": std::process::id(),
                    "focused": true,
                    "visible": true,
                    "rect": { "x": x, "y": y, "width": w, "height": h },
                    "deco_rect": { "x": 0, "y": 0, "width": 0, "height": 0 },
                    "window_rect": { "x": 0, "y": 0, "width": w, "height": h },
                    "nodes": [],
                    "floating_nodes": []
                }],
                "floating_nodes": []
            }],
            "floating_nodes": []
        }],
        "floating_nodes": []
    })
}

fn sway_workspaces_json() -> serde_json::Value {
    json!([{
        "name": "1",
        "output": "HEADLESS-1",
        "visible": true,
        "focused": true,
        "rect": { "x": 0, "y": 0, "width": 640, "height": 400 }
    }])
}

struct FakeSwayServer {
    stop: Arc<AtomicBool>,
    connections: Arc<AtomicUsize>,
    thread: Option<thread::JoinHandle<()>>,
}

impl FakeSwayServer {
    fn start(socket: &Path, app_id: &'static str, title: &'static str) -> Self {
        let listener = UnixListener::bind(socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let connections = Arc::new(AtomicUsize::new(0));
        let stop_flag = Arc::clone(&stop);
        let counter = Arc::clone(&connections);
        let thread = thread::spawn(move || {
            let tree = sway_tree_json(app_id, title, 10, 0, 0, 320, 400).to_string();
            let workspaces = sway_workspaces_json().to_string();
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        counter.fetch_add(1, Ordering::AcqRel);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                        let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
                        while !stop_flag.load(Ordering::Acquire) {
                            let mut header = [0u8; SWAY_HEADER_LEN];
                            match stream.read_exact(&mut header) {
                                Ok(()) => {
                                    let kind = u32::from_ne_bytes(header[10..14].try_into().unwrap());
                                    let body = if kind == SWAY_GET_WORKSPACES {
                                        workspaces.as_bytes()
                                    } else if kind == SWAY_GET_TREE {
                                        tree.as_bytes()
                                    } else {
                                        b"[]"
                                    };
                                    if stream.write_all(&sway_frame(kind, body)).is_err() {
                                        break;
                                    }
                                }
                                Err(err)
                                    if matches!(
                                        err.kind(),
                                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                    ) => {}
                                Err(_) => break,
                            }
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { stop, connections, thread: Some(thread) }
    }

    fn connection_count(&self) -> usize {
        self.connections.load(Ordering::Acquire)
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for FakeSwayServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn split_rgba() -> Vec<u8> {
    let mut rgba = Vec::with_capacity(SIZE.0 * SIZE.1 * 4);
    for _y in 0..SIZE.1 {
        for x in 0..SIZE.0 {
            rgba.extend_from_slice(if x < SIZE.0 / 2 { &MAGENTA } else { &BLUE });
        }
    }
    rgba
}

fn count_magenta_rgba(rgba: &[u8]) -> usize {
    rgba.as_chunks::<4>().0.iter().filter(|px| px[0] > 200 && px[1] < 50 && px[2] > 200).count()
}

fn count_blue_rgba(rgba: &[u8]) -> usize {
    rgba.as_chunks::<4>().0.iter().filter(|px| px[0] < 50 && px[1] > 80 && px[2] > 200).count()
}

fn make_window(id: u64, app_id: &str, title: &str, bounds: WindowRect, focused: bool) -> WindowInfo {
    WindowInfo {
        id: WindowId(id),
        app_id: Some(app_id.into()),
        title: Some(title.into()),
        pid: Some(1000 + id as u32),
        bounds,
        z_index: id as u32,
        is_visible: true,
        is_focused: focused,
        workspace: Some("1".into()),
        display: Some(1),
        ..WindowInfo::default()
    }
}

fn make_capturer(
    frames: Vec<Vec<u8>>,
    provider: &Arc<PrivacyMaskProvider>,
    preview: &GhostPreview,
    lens: Option<Arc<LensSlot>>,
) -> H264ScreenCapturer {
    let mut cap = H264ScreenCapturer::from_rgba_frames(ghost_display(), frames, SIZE.0 as u32, FPS).unwrap();
    cap.set_privacy(Arc::clone(provider));
    cap.set_preview(preview.clone());
    if let Some(slot) = lens {
        cap.set_lens(slot);
    }
    cap
}

struct SnapshotFeeder {
    windows: Arc<Mutex<(Vec<WindowInfo>, bool)>>,
    publisher: WindowSnapshotPublisher,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl SnapshotFeeder {
    fn start(initial: Vec<WindowInfo>, popups_known: bool) -> Self {
        let publisher = WindowSnapshotPublisher::new();
        let windows = Arc::new(Mutex::new((initial, popups_known)));
        let stop = Arc::new(AtomicBool::new(false));
        let publish = |pub_: &WindowSnapshotPublisher, state: &Mutex<(Vec<WindowInfo>, bool)>| {
            let (list, popups_known) = state.lock().unwrap().clone();
            pub_.publish_query(WindowQuery {
                taken_at: Instant::now(),
                capability: WindowTrackingCapability::Full,
                windows: list,
                shown_workspaces: vec![ShownWorkspace {
                    name: "1".into(),
                    bounds: WindowRect::new(0, 0, SIZE.0 as u32, SIZE.1 as u32),
                }],
                focus_known: true,
                popups_known,
            });
        };
        publish(&publisher, &windows);
        let p = publisher.clone();
        let w = Arc::clone(&windows);
        let s = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            while !s.load(Ordering::Acquire) {
                publish(&p, &w);
                thread::sleep(Duration::from_millis(8));
            }
        });
        Self { windows, publisher, stop, thread: Some(thread) }
    }

    fn publish_now(&self) {
        let (list, popups_known) = self.windows.lock().unwrap().clone();
        self.publisher.publish_query(WindowQuery {
            taken_at: Instant::now(),
            capability: WindowTrackingCapability::Full,
            windows: list,
            shown_workspaces: vec![ShownWorkspace {
                name: "1".into(),
                bounds: WindowRect::new(0, 0, SIZE.0 as u32, SIZE.1 as u32),
            }],
            focus_known: true,
            popups_known,
        });
    }

    fn set(&self, next: Vec<WindowInfo>) {
        self.windows.lock().unwrap().0 = next;
        self.publish_now();
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SnapshotFeeder {
    fn drop(&mut self) {
        self.stop();
    }
}

fn deny_rule(id: &str, app_id: &str) -> AppRule {
    AppRule {
        id: id.into(),
        label: app_id.into(),
        mode: RuleMode::Deny,
        matcher: AppMatch { app_id: Some(app_id.into()), ..AppMatch::default() },
        enabled: true,
        scope: RuleScope::Persistent,
    }
}

fn ghost_executor(provider: &Arc<PrivacyMaskProvider>) -> DesktopCommandExecutor {
    let config = ExecutorConfig {
        dry_run: true,
        display: ghost_display(),
        force_backend: Some(InputBackendKind::DryRun),
        ghost: None,
        privacy: Some(crate::input::InputPrivacy {
            provider: Arc::clone(provider),
            max_snapshot_age: crate::staleness_limit(FPS),
            settle: FOCUS_SETTLE,
        }),
    };
    DesktopCommandExecutor::new(config, Arc::default()).unwrap()
}

fn assert_blocked(result: &opendyv_protocol::CommandExecutionResult, expected: BlockReason) {
    assert!(!result.ok, "expected command blocked with {expected:?}, got ok");
    let code = expected.to_string();
    assert_eq!(result.error.as_deref(), Some(code.as_str()), "unexpected error: {:?}", result.error);
}

#[test]
fn ghost_tracker_binds_only_to_ghost_swaysock_and_never_touches_host() {
    let host_dir = tempfile::tempdir().unwrap();
    let ghost_dir = tempfile::tempdir().unwrap();

    let host_sway_path = host_dir.path().join("sway-ipc.9999.sock");
    let host_sway = FakeSwayServer::start(&host_sway_path, "org.host.SecretVault", "Host Bank 99999");

    let ghost_wayland_path = ghost_dir.path().join("wayland-1");
    let _ghost_wayland = UnixListener::bind(&ghost_wayland_path).unwrap();
    let ghost_sway_path = ghost_dir.path().join("sway-ipc.1.sock");
    let ghost_sway = FakeSwayServer::start(&ghost_sway_path, "org.ghost.Editor", "Ghost Notes");

    let target =
        GhostTarget::from_sockets_for_test(ghost_wayland_path.clone(), ghost_dir.path().join("eis"), ghost_display());
    assert_eq!(target.sway_ipc_socket().as_deref(), Some(ghost_sway_path.as_path()));
    assert_eq!(
        target.dbus_address().as_deref(),
        Some(format!("unix:path={}/bus", ghost_dir.path().display()).as_str())
    );

    let tracker = target.window_tracker().expect("ghost tracker binds to ghost sway-ipc socket");
    let query = tracker.query().expect("ghost tracker queries ghost compositor");
    assert_eq!(query.windows.len(), 1);
    assert_eq!(query.windows[0].app_id.as_deref(), Some("org.ghost.Editor"));
    assert_eq!(query.windows[0].title.as_deref(), Some("Ghost Notes"));
    assert_eq!(host_sway.connection_count(), 0, "ghost tracker must never connect to host sway socket");
    assert!(ghost_sway.connection_count() >= 1, "ghost tracker must connect to ghost sway socket");
}

#[tokio::test]
async fn ghost_privacy_fails_closed_without_host_fallback_on_missing_disconnected_and_stale_tracking() {
    let host_dir = tempfile::tempdir().unwrap();
    let ghost_dir = tempfile::tempdir().unwrap();

    let host_sway_path = host_dir.path().join("sway-ipc.9999.sock");
    let host_sway = FakeSwayServer::start(&host_sway_path, "org.host.SecretVault", "Host Bank 99999");

    // Case 1: Missing ghost Sway IPC socket must refuse to build a tracker and never fall back to host.
    let ghost_wayland_path = ghost_dir.path().join("wayland-1");
    let _ghost_wayland = UnixListener::bind(&ghost_wayland_path).unwrap();
    let target =
        GhostTarget::from_sockets_for_test(ghost_wayland_path.clone(), ghost_dir.path().join("eis"), ghost_display());
    assert!(target.window_tracker().is_err(), "missing ghost sway-ipc socket must fail");
    assert_eq!(host_sway.connection_count(), 0);

    // Case 2: Live ghost Sway IPC disconnects mid-session -> fail closed (curtain on video + preview, block input).
    let ghost_sway_path = ghost_dir.path().join("sway-ipc.2.sock");
    let mut ghost_sway = FakeSwayServer::start(&ghost_sway_path, "org.ghost.Editor", "Ghost Notes");
    let tracker = target.window_tracker().unwrap();
    let publisher = WindowSnapshotPublisher::new();
    let initial = publisher.refresh(&tracker);
    assert!(!initial.is_failed());
    assert_eq!(initial.windows()[0].app_id.as_deref(), Some("org.ghost.Editor"));
    assert_eq!(host_sway.connection_count(), 0);

    let mut policy = PrivacyPolicy::default();
    policy.app_rules.push(deny_rule("deny-vault", "org.ghost.Vault"));
    let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, policy).unwrap();
    let provider =
        Arc::new(PrivacyMaskProvider::new(handle).with_windows(publisher.clone()).with_ghost_isolation(None));
    let preview = GhostPreview::default();

    // Disconnect the ghost Sway IPC server and refresh -> failed snapshot must fail closed without host fallback.
    ghost_sway.shutdown();
    std::fs::remove_file(&ghost_sway_path).unwrap();
    let failed = publisher.refresh(&tracker);
    assert!(failed.is_failed() && failed.windows().is_empty());

    let mut capturer = make_capturer(vec![split_rgba(), split_rgba()], &provider, &preview, None);
    let _encoded = capturer.capture_and_encode().unwrap();
    let preview_frame = preview.latest().expect("curtained ghost preview frame");
    assert_eq!(count_magenta_rgba(&preview_frame.rgba), 0, "curtained preview must leak no magenta pixels");
    assert_eq!(count_blue_rgba(&preview_frame.rgba), 0, "curtained preview must leak no blue pixels");
    assert!(provider.health().fail_closed().is_some(), "provider must be fail-closed after disconnect");

    let executor = ghost_executor(&provider);
    let click = parse_dsl_line("click 480,200").unwrap();
    let result = executor.execute("c1", &click).await;
    assert_blocked(&result, BlockReason::MaskSourceUnavailable);
    assert_eq!(host_sway.connection_count(), 0, "disconnect must never trigger host fallback");

    // Case 3: Stale ghost snapshot -> fail closed (curtain on video + preview, block input).
    let stale_pub = WindowSnapshotPublisher::new();
    stale_pub.publish_query(WindowQuery {
        taken_at: Instant::now() - Duration::from_secs(10),
        capability: WindowTrackingCapability::Full,
        windows: vec![make_window(1, "org.ghost.Editor", "Ghost Notes", WindowRect::new(320, 0, 320, 400), true)],
        shown_workspaces: vec![],
        focus_known: true,
        popups_known: false,
    });
    let mut policy = PrivacyPolicy::default();
    policy.app_rules.push(deny_rule("deny-vault", "org.ghost.Vault"));
    let stale_handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, policy).unwrap();
    let stale_provider =
        Arc::new(PrivacyMaskProvider::new(stale_handle).with_windows(stale_pub).with_ghost_isolation(None));
    let stale_preview = GhostPreview::default();
    let mut stale_cap = make_capturer(vec![split_rgba()], &stale_provider, &stale_preview, None);
    let _ = stale_cap.capture_and_encode().unwrap();
    let stale_frame = stale_preview.latest().expect("stale ghost preview curtain");
    assert_eq!(count_magenta_rgba(&stale_frame.rgba), 0, "stale preview must be curtained");
    assert_eq!(count_blue_rgba(&stale_frame.rgba), 0, "stale preview must be curtained");

    let stale_exec = ghost_executor(&stale_provider);
    let stale_res = stale_exec.execute("c2", &click).await;
    assert_blocked(&stale_res, BlockReason::MaskSourceUnavailable);
    assert_eq!(host_sway.connection_count(), 0, "stale tracking must never trigger host fallback");
}

#[tokio::test]
async fn ghost_a11y_isolation_binds_only_to_ghost_dbus_and_fails_closed_when_missing() {
    let dir = tempfile::tempdir().unwrap();
    let missing_bus = format!("unix:path={}/nonexistent-ghost-bus", dir.path().display());
    let feeder = SnapshotFeeder::start(
        vec![make_window(1, "org.ghost.Editor", "Ghost Notes", WindowRect::new(0, 0, 640, 400), true)],
        false,
    );
    let mut policy = PrivacyPolicy::default();
    policy.shields.mask_password_fields = true;
    let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, policy).unwrap();
    let provider = Arc::new(
        PrivacyMaskProvider::new(handle).with_windows(feeder.publisher.clone()).with_ghost_isolation(Some(missing_bus)),
    );
    let preview = GhostPreview::default();
    let mut capturer = make_capturer(vec![split_rgba()], &provider, &preview, None);
    let _ = capturer.capture_and_encode().unwrap();
    let frame = preview.latest().expect("curtained preview when ghost AT-SPI2 bus is missing");
    assert_eq!(count_magenta_rgba(&frame.rgba), 0);
    assert_eq!(count_blue_rgba(&frame.rgba), 0);
    assert!(provider.health().fail_closed().is_some(), "missing ghost bus must fail closed");

    let executor = ghost_executor(&provider);
    let res = executor.execute("t1", &parse_dsl_line("type hello").unwrap()).await;
    assert_blocked(&res, BlockReason::MaskSourceUnavailable);
}

#[tokio::test]
async fn ghost_sway_popup_shield_covers_output_while_denied_app_is_visible() {
    let vault = make_window(1, "org.ghost.Vault", "Ghost Vault", WindowRect::new(0, 0, 320, 400), false);
    let editor = make_window(2, "org.ghost.Editor", "Ghost Editor", WindowRect::new(320, 0, 320, 400), true);
    let feeder = SnapshotFeeder::start(vec![vault, editor], false);

    let policy = PrivacyPolicy {
        mask_style: MaskStyle::SolidBlack,
        app_policy_mode: AppPolicyMode::Denylist,
        app_rules: vec![deny_rule("deny-vault", "org.ghost.Vault")],
        ..Default::default()
    };
    let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, policy).unwrap();
    let provider =
        Arc::new(PrivacyMaskProvider::new(handle).with_windows(feeder.publisher.clone()).with_ghost_isolation(None));
    let preview = GhostPreview::default();
    let executor = ghost_executor(&provider);
    let mut capturer = make_capturer(vec![split_rgba(); 2], &provider, &preview, None);

    // Sway reports `popups_known: false`, so a visible denied app covers the whole ghost output in
    // both encoded video and GhostPreview and blocks clicks across the output.
    let _ = capturer.capture_and_encode().unwrap();
    let frame_sway = preview.latest().unwrap();
    assert_eq!(count_magenta_rgba(&frame_sway.rgba), 0, "denied ghost app must be redacted in GhostPreview");
    assert_eq!(count_blue_rgba(&frame_sway.rgba), 0, "sway output-wide popup shield masks sibling area");
    assert_blocked(&executor.execute("sw0", &parse_dsl_line("click 480,200").unwrap()).await, BlockReason::DeniedApp);
}

#[tokio::test]
async fn ghost_preview_and_input_enforce_app_rules_regions_lens_and_curtain() {
    let vault = make_window(1, "org.ghost.Vault", "Ghost Vault", WindowRect::new(0, 0, 320, 400), false);
    let editor = make_window(2, "org.ghost.Editor", "Ghost Editor", WindowRect::new(320, 0, 320, 400), true);
    let feeder = SnapshotFeeder::start(vec![vault.clone(), editor.clone()], true);

    let policy = PrivacyPolicy {
        mask_style: MaskStyle::SolidBlack,
        app_policy_mode: AppPolicyMode::Denylist,
        app_rules: vec![deny_rule("deny-vault", "org.ghost.Vault")],
        ..Default::default()
    };
    let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, policy).unwrap();
    let provider = Arc::new(
        PrivacyMaskProvider::new(handle.clone()).with_windows(feeder.publisher.clone()).with_ghost_isolation(None),
    );
    let preview = GhostPreview::default();
    let executor = ghost_executor(&provider);
    let lens_slot = executor.lens().unwrap();
    let mut capturer = make_capturer(vec![split_rgba(); 12], &provider, &preview, Some(Arc::clone(&lens_slot)));

    // 1. Selective app deny rule: denied vault is masked in GhostPreview & blocked for input while
    // allowed editor stays visible & interactive.
    let _ = capturer.capture_and_encode().unwrap();
    let frame = preview.latest().unwrap();
    assert_eq!((frame.width, frame.height), (SIZE.0 as u32, SIZE.1 as u32));
    assert_eq!(count_magenta_rgba(&frame.rgba), 0, "denied ghost app must be redacted in GhostPreview");
    assert!(count_blue_rgba(&frame.rgba) > 10_000, "allowed ghost app must remain visible in GhostPreview");
    assert_blocked(&executor.execute("a1", &parse_dsl_line("click 100,200").unwrap()).await, BlockReason::DeniedApp);
    assert!(executor.execute("a2", &parse_dsl_line("click 480,200").unwrap()).await.ok);

    // 2. Live region mask (Exclude) & Spotlight: redacts GhostPreview and blocks input.
    let exclude = RegionMask {
        id: "z-exclude".into(),
        label: "Exclude top-right".into(),
        kind: RegionKind::Exclude,
        display: None,
        rect: NormalizedRect::new(0.5, 0.0, 0.5, 0.5).unwrap(),
        enabled: true,
        scope: RuleScope::Session,
    };
    handle.update(PolicyEdit::AddRegion(exclude), PolicyOrigin::Session).unwrap();
    let _ = capturer.capture_and_encode().unwrap();
    let frame_excluded = preview.latest().unwrap();
    let blue_before_exclude = count_blue_rgba(&frame.rgba);
    let blue_after_exclude = count_blue_rgba(&frame_excluded.rgba);
    assert!(
        blue_after_exclude < blue_before_exclude * 2 / 3,
        "exclude region must redact GhostPreview ({blue_after_exclude} vs {blue_before_exclude})"
    );
    assert_blocked(&executor.execute("r1", &parse_dsl_line("click 480,100").unwrap()).await, BlockReason::MaskedRegion);
    assert!(executor.execute("r2", &parse_dsl_line("click 480,300").unwrap()).await.ok);

    // Switch to Spotlight on bottom-right quadrant only.
    handle.update(PolicyEdit::RemoveRegion("z-exclude".into()), PolicyOrigin::Session).unwrap();
    let spotlight = RegionMask {
        id: "z-spot".into(),
        label: "Spotlight bottom-right".into(),
        kind: RegionKind::Spotlight,
        display: None,
        rect: NormalizedRect::new(0.75, 0.5, 0.25, 0.5).unwrap(),
        enabled: true,
        scope: RuleScope::Session,
    };
    handle.update(PolicyEdit::AddRegion(spotlight), PolicyOrigin::Session).unwrap();
    let _ = capturer.capture_and_encode().unwrap();
    let frame_spot = preview.latest().unwrap();
    let blue_spot = count_blue_rgba(&frame_spot.rgba);
    assert!(blue_spot > 0 && blue_spot < blue_before_exclude / 3, "spotlight must mask outside area ({blue_spot})");
    assert_blocked(
        &executor.execute("s1", &parse_dsl_line("click 400,300").unwrap()).await,
        BlockReason::OutsideGeofence,
    );
    assert!(executor.execute("s2", &parse_dsl_line("click 560,300").unwrap()).await.ok);
    handle.update(PolicyEdit::RemoveRegion("z-spot".into()), PolicyOrigin::Session).unwrap();

    // 3. App Lens on org.ghost.Editor: crops both video & GhostPreview, remaps coordinates, pauses when target hides.
    let scope =
        LensScope::from(LensTarget::App(AppMatch { app_id: Some("org.ghost.Editor".into()), ..Default::default() }));
    let initial_rect = WindowRect::from(&ghost_display());
    let encoded_size = capturer.lens_frame_size(initial_rect).unwrap();
    lens_slot.show(scope, initial_rect, encoded_size).unwrap();
    let encoded_lens = capturer.capture_and_encode().unwrap();
    let frame_lens = preview.latest().unwrap();
    assert_eq!((encoded_lens.width, encoded_lens.height), (320, 400), "encoded video must crop to lensed ghost window");
    assert_eq!((frame_lens.width, frame_lens.height), (320, 400), "GhostPreview must crop to lensed ghost window");
    assert_eq!(count_magenta_rgba(&frame_lens.rgba), 0, "lensed preview must never expose sibling vault pixels");
    assert!(count_blue_rgba(&frame_lens.rgba) > 10_000, "lensed preview must show lensed editor");
    assert!(executor.execute("l1", &parse_dsl_line("click 160,200").unwrap()).await.ok);

    // Hide the lensed editor -> both video and GhostPreview curtain cleanly and input refuses with LensPaused.
    feeder.set(vec![vault.clone()]);
    tokio::time::sleep(Duration::from_millis(30)).await;
    let _ = capturer.capture_and_encode().unwrap();
    let frame_paused = preview.latest().unwrap();
    assert_eq!(count_magenta_rgba(&frame_paused.rgba), 0, "paused lens preview must be curtained");
    assert_eq!(count_blue_rgba(&frame_paused.rgba), 0, "paused lens preview must be curtained");
    assert_blocked(&executor.execute("l2", &parse_dsl_line("click 160,200").unwrap()).await, BlockReason::LensPaused);

    // Restore editor and clear lens.
    feeder.set(vec![vault, editor]);
    tokio::time::sleep(Duration::from_millis(30)).await;
    lens_slot.clear();

    // 4. Panic curtain: curtains video & GhostPreview and refuses every command except Release.
    handle.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
    let _ = capturer.capture_and_encode().unwrap();
    let frame_curtain = preview.latest().unwrap();
    assert_eq!(count_magenta_rgba(&frame_curtain.rgba), 0, "panic curtain must hide vault in preview");
    assert_eq!(count_blue_rgba(&frame_curtain.rgba), 0, "panic curtain must hide editor in preview");
    assert_blocked(
        &executor.execute("p1", &parse_dsl_line("click 480,200").unwrap()).await,
        BlockReason::CurtainActive,
    );
    assert!(executor.execute("p2", &CommandBody::empty(CommandKind::Release)).await.ok);

    // Lower curtain and verify restoration.
    handle.update(PolicyEdit::SetCurtain(false), PolicyOrigin::Session).unwrap();
    let _ = capturer.capture_and_encode().unwrap();
    let frame_restored = preview.latest().unwrap();
    assert_eq!(count_magenta_rgba(&frame_restored.rgba), 0, "deny rule remains active after curtain drops");
    assert!(count_blue_rgba(&frame_restored.rgba) > 10_000, "allowed editor returns after curtain drops");
    assert!(executor.execute("p3", &parse_dsl_line("click 480,200").unwrap()).await.ok);
}

#[tokio::test]
async fn ghost_takeover_and_hand_back_preserve_privacy_preview_and_input_barriers() {
    let vault = make_window(1, "org.ghost.Vault", "Ghost Vault", WindowRect::new(0, 0, 320, 400), false);
    let editor = make_window(2, "org.ghost.Editor", "Ghost Editor", WindowRect::new(320, 0, 320, 400), true);
    let publisher = WindowSnapshotPublisher::new();
    let publish_at = |taken_at: Instant, windows: Vec<WindowInfo>| {
        publisher.publish_query(WindowQuery {
            taken_at,
            capability: WindowTrackingCapability::Full,
            windows,
            shown_workspaces: vec![],
            focus_known: true,
            popups_known: true,
        });
    };
    publish_at(Instant::now(), vec![vault.clone(), editor.clone()]);

    let policy = PrivacyPolicy {
        mask_style: MaskStyle::SolidBlack,
        app_rules: vec![deny_rule("deny-vault", "org.ghost.Vault")],
        ..Default::default()
    };
    let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, policy).unwrap();
    let provider =
        Arc::new(PrivacyMaskProvider::new(handle.clone()).with_windows(publisher.clone()).with_ghost_isolation(None));
    let preview = GhostPreview::default();
    let executor = ghost_executor(&provider);
    let mut capturer = make_capturer(vec![split_rgba(); 8], &provider, &preview, None);

    // Baseline before takeover: input on editor succeeds.
    assert!(executor.execute("b0", &parse_dsl_line("click 480,200").unwrap()).await.ok);

    // Begin #170 user takeover.
    executor.begin_user_takeover().await.unwrap();
    assert!(executor.is_user_takeover());
    assert!(provider.is_takeover_active());

    // During takeover, every agent action except Release/Inspect is refused.
    for dsl in ["move 480,200", "click 480,200", "type hello", "press Return", "hotkey Ctrl+s", "scroll -3,0"] {
        let res = executor.execute("tk", &parse_dsl_line(dsl).unwrap()).await;
        assert!(!res.ok, "command {dsl} must be refused during takeover");
        assert!(
            res.error.as_deref().is_some_and(|e| e.contains("takeover")),
            "expected takeover error for {dsl}, got {:?}",
            res.error
        );
    }
    assert!(executor.execute("tk-rel", &CommandBody::empty(CommandKind::Release)).await.ok);
    assert!(executor.execute("tk-ins", &CommandBody::empty(CommandKind::Inspect)).await.ok);

    // During takeover, video + GhostPreview STILL enforce app rules and live policy edits (e.g., curtain).
    publish_at(Instant::now(), vec![vault.clone(), editor.clone()]);
    let stop = Arc::new(AtomicBool::new(false));
    let p_bg = publisher.clone();
    let v_bg = vault.clone();
    let e_bg = editor.clone();
    let s_bg = Arc::clone(&stop);
    let bg = thread::spawn(move || {
        while !s_bg.load(Ordering::Acquire) {
            p_bg.publish_query(WindowQuery {
                taken_at: Instant::now(),
                capability: WindowTrackingCapability::Full,
                windows: vec![v_bg.clone(), e_bg.clone()],
                shown_workspaces: vec![],
                focus_known: true,
                popups_known: true,
            });
            thread::sleep(Duration::from_millis(8));
        }
    });
    let _ = capturer.capture_and_encode().unwrap();
    let frame_during = preview.latest().unwrap();
    assert_eq!(count_magenta_rgba(&frame_during.rgba), 0, "denied app stays redacted during takeover");
    assert!(
        count_blue_rgba(&frame_during.rgba) > 10_000,
        "allowed app stays visible during takeover (health={:?}, mask={:?}, latest={:?})",
        provider.health().fail_closed(),
        provider.health().frame_mask(),
        provider.latest_windows()
    );

    // Live panic curtain activated during takeover must immediately curtain GhostPreview.
    handle.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
    let _ = capturer.capture_and_encode().unwrap();
    let frame_curtained = preview.latest().unwrap();
    assert_eq!(count_blue_rgba(&frame_curtained.rgba), 0, "curtain applies during takeover");
    handle.update(PolicyEdit::SetCurtain(false), PolicyOrigin::Session).unwrap();
    let _ = capturer.capture_and_encode().unwrap();
    let frame_resumed = preview.latest().unwrap();
    assert!(count_blue_rgba(&frame_resumed.rgba) > 10_000, "uncurtained frame restores editor during takeover");

    stop.store(true, Ordering::Release);
    bg.join().unwrap();

    // End user takeover (hand-back): snapshot from BEFORE hand-back must be rejected until fresh post-settle tracking.
    let pre_hand_back_ts = Instant::now();
    publish_at(pre_hand_back_ts, vec![vault.clone(), editor.clone()]);
    executor.end_user_takeover();
    assert!(!executor.is_user_takeover());
    assert!(!provider.is_takeover_active());
    assert!(provider.hand_back_at().is_some());

    // Pre-hand-back snapshot cannot authorize agent input.
    let stale_res = executor.execute("hb1", &parse_dsl_line("type after-handback").unwrap()).await;
    assert_blocked(&stale_res, BlockReason::WindowTrackingUnavailable);

    // Wait past FOCUS_SETTLE; if user focused denied Vault during takeover, fresh snapshot + written
    // post-hand-back IDR still blocks typing with DeniedApp (and before the IDR write completes,
    // agent input stays blocked even with a fresh post-settle snapshot).
    tokio::time::sleep(FOCUS_SETTLE + Duration::from_millis(20)).await;
    let vault_focused = make_window(1, "org.ghost.Vault", "Ghost Vault", WindowRect::new(0, 0, 320, 400), true);
    let editor_unfocused = make_window(2, "org.ghost.Editor", "Ghost Editor", WindowRect::new(320, 0, 320, 400), false);
    publish_at(Instant::now(), vec![vault_focused.clone(), editor_unfocused.clone()]);
    let pre_idr_res = executor.execute("hb-pre-idr", &parse_dsl_line("type before-idr").unwrap()).await;
    assert_blocked(&pre_idr_res, BlockReason::WindowTrackingUnavailable);

    // Encode the post-hand-back IDR frame, verify it is still blocked BEFORE transport records
    // keyframe written, then record keyframe written so normal policy evaluation resumes.
    publish_at(Instant::now(), vec![vault_focused.clone(), editor_unfocused.clone()]);
    let stop2 = Arc::new(AtomicBool::new(false));
    let p_bg2 = publisher.clone();
    let shared_bg2 = Arc::new(Mutex::new(vec![vault_focused.clone(), editor_unfocused.clone()]));
    let w_bg2 = Arc::clone(&shared_bg2);
    let s_bg2 = Arc::clone(&stop2);
    let bg2 = thread::spawn(move || {
        while !s_bg2.load(Ordering::Acquire) {
            let windows = w_bg2.lock().unwrap().clone();
            p_bg2.publish_query(WindowQuery {
                taken_at: Instant::now(),
                capability: WindowTrackingCapability::Full,
                windows,
                shown_workspaces: vec![],
                focus_known: true,
                popups_known: true,
            });
            thread::sleep(Duration::from_millis(8));
        }
    });
    let after_hb = capturer.capture_and_encode().unwrap();
    assert!(after_hb.is_keyframe, "post-hand-back frame must be an IDR keyframe");

    // Still blocked before SessionVideo calls record_keyframe_written!
    let pre_write_res = executor.execute("hb-pre-write", &parse_dsl_line("type pre-write").unwrap()).await;
    assert_blocked(&pre_write_res, BlockReason::WindowTrackingUnavailable);

    // Once the transport records the post-hand-back IDR write, vault focus is refused as DeniedApp.
    provider.health().record_keyframe_written(after_hb.protect_epoch);
    let denied_res = executor.execute("hb2", &parse_dsl_line("type secret").unwrap()).await;
    assert_blocked(&denied_res, BlockReason::DeniedApp);

    // Once user returns focus to allowed Editor, agent input resumes cleanly.
    *shared_bg2.lock().unwrap() = vec![vault, editor];
    tokio::time::sleep(Duration::from_millis(25)).await;
    let hb3 = executor.execute("hb3", &parse_dsl_line("type allowed").unwrap()).await;
    stop2.store(true, Ordering::Release);
    bg2.join().unwrap();
    assert!(hb3.ok, "expected allowed input after hand-back settled: {:?}", hb3.error);
}

#[tokio::test]
async fn ghost_hand_back_enforces_fresh_snapshot_and_idr_even_under_default_policy() {
    let editor = make_window(1, "org.ghost.Editor", "Ghost Editor", WindowRect::new(0, 0, 640, 400), true);
    let publisher = WindowSnapshotPublisher::new();
    let publish_now = || {
        publisher.publish_query(WindowQuery {
            taken_at: Instant::now(),
            capability: WindowTrackingCapability::Full,
            windows: vec![editor.clone()],
            shown_workspaces: vec![],
            focus_known: true,
            popups_known: false,
        });
    };
    publish_now();

    // Default policy: NO app rules, NO regions, NO App Lens.
    let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, PrivacyPolicy::default()).unwrap();
    let provider =
        Arc::new(PrivacyMaskProvider::new(handle).with_windows(publisher.clone()).with_ghost_isolation(None));
    let preview = GhostPreview::default();
    let executor = ghost_executor(&provider);
    let mut capturer = make_capturer(vec![split_rgba(); 4], &provider, &preview, None);

    // Encode initial frame so video stream is active and record its IDR write.
    let first = capturer.capture_and_encode().unwrap();
    assert!(first.is_keyframe);
    provider.health().record_keyframe_written(first.protect_epoch);
    assert!(!provider.needs_windows(Instant::now()), "default policy needs no continuous tracking before hand-back");

    // Register a probe hook alongside DesktopCommandExecutor's live hook to prove provider.begin_takeover()
    // triggers live release hooks directly on the provider without needing direct executor access.
    let hook_fired = Arc::new(AtomicUsize::new(0));
    let hook_flag = Arc::clone(&hook_fired);
    let hook: Arc<crate::privacy::CurtainHook> = Arc::new(move || {
        hook_flag.fetch_add(1, Ordering::AcqRel);
    });
    provider.on_takeover_started(&hook);

    // Start takeover via provider alone (as LauncherPolicy::begin_takeover does in a live session).
    provider.begin_takeover();
    assert_eq!(hook_fired.load(Ordering::Acquire), 1, "begin_takeover must invoke registered live release hooks");
    assert!(executor.is_user_takeover(), "executor observes live provider takeover state");
    let during = executor.execute("def-tk", &parse_dsl_line("click 320,200").unwrap()).await;
    assert!(!during.ok && during.error.as_deref().is_some_and(|e| e.contains("takeover")));

    // End takeover via provider alone: even under Default policy, needs_windows activates, a
    // pre-hand-back snapshot is refused, and input stays refused until BOTH fresh post-settle
    // snapshot AND post-hand-back IDR keyframe write complete.
    provider.end_takeover();
    assert!(provider.needs_windows(Instant::now()), "hand-back must activate window refresh even on Default policy");

    // 1. Pre-hand-back snapshot is refused even after IDR is written.
    let after_hb = capturer.capture_and_encode().unwrap();
    assert!(after_hb.is_keyframe, "hand-back must force IDR even under Default policy");

    // 2. Fresh post-settle snapshot alone is STILL refused before record_keyframe_written!
    tokio::time::sleep(FOCUS_SETTLE + Duration::from_millis(20)).await;
    publish_now();
    let before_write = executor.execute("def-pre-write", &parse_dsl_line("click 320,200").unwrap()).await;
    assert_blocked(&before_write, BlockReason::WindowTrackingUnavailable);

    // 3. Once transport records the post-hand-back IDR write AND a fresh post-settle snapshot exists,
    //    agent input succeeds and default policy stops forcing continuous window polling.
    provider.health().record_keyframe_written(after_hb.protect_epoch);
    tokio::time::sleep(FOCUS_SETTLE + Duration::from_millis(20)).await;
    publish_now();
    let after_all = executor.execute("def-ok", &parse_dsl_line("click 320,200").unwrap()).await;
    assert!(after_all.ok, "expected click to succeed once snapshot + IDR write settled: {:?}", after_all.error);
    assert!(!provider.needs_windows(Instant::now()), "hand-back barrier clears once settled");
}

#[tokio::test]
async fn ghost_hand_back_before_first_capture_still_blocks_until_idr_written() {
    let editor = make_window(1, "org.ghost.Editor", "Ghost Editor", WindowRect::new(0, 0, 640, 400), true);
    let publisher = WindowSnapshotPublisher::new();
    let publish_now = || {
        publisher.publish_query(WindowQuery {
            taken_at: Instant::now(),
            capability: WindowTrackingCapability::Full,
            windows: vec![editor.clone()],
            shown_workspaces: vec![],
            focus_known: true,
            popups_known: false,
        });
    };
    publish_now();

    // Video is enabled, but NO frame has been captured yet (`frame_mask()` is still None).
    let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, PrivacyPolicy::default()).unwrap();
    let provider = Arc::new(
        PrivacyMaskProvider::new(handle)
            .with_windows(publisher.clone())
            .with_ghost_isolation(None)
            .with_video_enabled(true),
    );
    let preview = GhostPreview::default();
    let executor = ghost_executor(&provider);
    assert!(provider.health().frame_mask().is_none(), "no frame has been captured yet");

    // Takeover starts and ends BEFORE frame 0 is ever captured.
    provider.begin_takeover();
    provider.end_takeover();
    tokio::time::sleep(FOCUS_SETTLE + Duration::from_millis(20)).await;
    publish_now();

    // Even with a fresh post-settle snapshot, input must stay blocked until the first IDR is written.
    let pre_first = executor.execute("pre-first", &parse_dsl_line("click 320,200").unwrap()).await;
    assert_blocked(&pre_first, BlockReason::WindowTrackingUnavailable);
    assert!(provider.hand_back().is_some(), "hand-back barrier must NOT clear before first IDR write");

    // Once capture encodes frame 0 (IDR) and transport records keyframe written, input resumes cleanly.
    let mut capturer = make_capturer(vec![split_rgba(); 2], &provider, &preview, None);
    let first = capturer.capture_and_encode().unwrap();
    assert!(first.is_keyframe);
    provider.health().record_keyframe_written(first.protect_epoch);
    tokio::time::sleep(FOCUS_SETTLE + Duration::from_millis(20)).await;
    publish_now();
    let ok = executor.execute("post-first", &parse_dsl_line("click 320,200").unwrap()).await;
    assert!(ok.ok, "expected click to succeed after first IDR write + fresh snapshot: {:?}", ok.error);
    assert!(provider.hand_back().is_none(), "hand-back barrier clears once first IDR write settles");
}

#[test]
fn ghost_hand_back_forces_fresh_idr_keyframe() {
    let feeder = SnapshotFeeder::start(
        vec![make_window(1, "org.ghost.Editor", "Ghost Editor", WindowRect::new(320, 0, 320, 400), true)],
        false,
    );
    let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, PrivacyPolicy::default()).unwrap();
    let provider =
        Arc::new(PrivacyMaskProvider::new(handle).with_windows(feeder.publisher.clone()).with_ghost_isolation(None));
    let preview = GhostPreview::default();
    let mut capturer = make_capturer(vec![split_rgba(); 4], &provider, &preview, None);

    let first = capturer.capture_and_encode().unwrap();
    assert!(first.is_keyframe);
    let second = capturer.capture_and_encode().unwrap();
    assert!(!second.is_keyframe, "normal second frame should be inter-coded");

    provider.begin_takeover();
    provider.end_takeover();
    let after_hand_back = capturer.capture_and_encode().unwrap();
    assert!(after_hand_back.is_keyframe, "hand-back must force a fresh IDR keyframe");
}
