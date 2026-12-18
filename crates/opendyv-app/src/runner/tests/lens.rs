use clap::Parser;
use opendyv_lab::mock::{MockConfig, MockServer};
use opendyv_platform::{LensScope, WindowId, WindowInfo, WindowQuery, WindowTrackingCapability};
use opendyv_protocol::parse_dsl_line;

use super::*;
use crate::preferences::Preferences;

const SIZE: (u32, u32) = (320, 180);
const FPS: u32 = 4;
const EDITOR: (i32, i32, u32, u32) = (40, 20, 160, 100);

fn display() -> DisplayInfo {
    DisplayInfo {
        id: 1,
        name: "Test-1".into(),
        x: 0,
        y: 0,
        width: SIZE.0,
        height: SIZE.1,
        scale_factor: 1.0,
        is_primary: true,
    }
}

fn editor() -> WindowInfo {
    let (x, y, width, height) = EDITOR;
    WindowInfo {
        id: WindowId(7),
        app_id: Some("org.example.Editor".into()),
        bounds: WindowRect::new(x, y, width, height),
        is_visible: true,
        is_focused: true,
        ..WindowInfo::default()
    }
}

struct Desktop {
    capability: WindowTrackingCapability,
    windows: Vec<WindowInfo>,
}

impl Desktop {
    fn with(windows: Vec<WindowInfo>) -> Box<dyn WindowTracker> {
        Box::new(Self { capability: WindowTrackingCapability::Full, windows })
    }
}

impl WindowTracker for Desktop {
    fn capability(&self) -> WindowTrackingCapability {
        self.capability.clone()
    }

    fn query(&self) -> Result<WindowQuery, String> {
        Ok(WindowQuery {
            taken_at: Instant::now(),
            capability: self.capability.clone(),
            windows: self.windows.clone(),
            shown_workspaces: vec![opendyv_platform::ShownWorkspace {
                name: "1".into(),
                bounds: WindowRect::new(0, 0, SIZE.0, SIZE.1),
            }],
            focus_known: true,
            popups_known: true,
        })
    }
}

fn run_options(flags: &[&str]) -> RunOptions {
    let argv = [&["opendyv", "run", "--dry-run", "--no-audio", "--no-ice-servers"][..], flags, &["go"]].concat();
    let crate::Commands::Run(args) = crate::Cli::try_parse_from(argv).unwrap().command else { unreachable!() };
    let mut options = RunOptions::from(args);
    options.privacy.preferences = Some(Preferences::default());
    options
}

type Tracker = Result<Box<dyn WindowTracker>, String>;

async fn bind(flags: &[&str], tracker: Tracker) -> Result<SessionPrivacy> {
    SessionPrivacy::bind(&run_options(flags).privacy, tracker, &display(), FPS).await
}

#[tokio::test]
async fn a_lens_never_starts_without_window_positions_to_follow() {
    let identity_only =
        Box::new(Desktop { capability: WindowTrackingCapability::IdentityOnly, windows: vec![editor()] });
    let trackers: [(Tracker, &str); 4] = [
        (Err(GHOST_WINDOWS.into()), GHOST_WINDOWS),
        (Err("this desktop hides windows".into()), "this desktop hides windows"),
        (Ok(identity_only), "reads no window positions"),
        (Ok(Desktop::with(Vec::new())), "no window of that app"),
    ];
    for (tracker, why) in trackers {
        let error = bind(&["--app-lens", "org.example.Editor"], tracker).await.err().unwrap().to_string();
        assert!(error.starts_with("--app-lens") && error.contains("did not start") && error.contains(why), "{error}");
    }
    let error = bind(&["--workspace-lens", "2"], Err("no tracker".into())).await.err().unwrap().to_string();
    assert!(error.starts_with("--workspace-lens") && error.contains("--app-lens portal"), "{error}");

    let portal = bind(&["--app-lens", "portal"], Err("this desktop hides windows".into())).await.unwrap();
    assert_eq!(portal.lens(), Some(&SessionLens::Portal), "the portal streams a window without a tracker");
    assert_eq!(bind(&[], Err("no tracker".into())).await.unwrap().lens(), None);
}

#[tokio::test]
async fn a_lens_session_without_video_or_on_a_ghost_stops_before_signaling() {
    let server = MockServer::start(MockConfig::default()).await.unwrap();
    let url = server.signaling_url();
    let mut opts = run_options(&["--no-video", "--signaling-url", &url]);
    opts.privacy.lens = run_options(&["--app-lens", "org.example.Editor"]).privacy.lens;
    let error =
        run_with_hooks(opts, async { Ok(test_creds()) }, None, std::future::pending()).await.unwrap_err().to_string();
    assert!(error.contains("--app-lens") && error.contains("needs video"), "{error}");
    assert!(server.requests().is_empty(), "nothing reached signaling");
    server.shutdown().await;

    for flags in [&["--app-lens", "org.example.Editor"][..], &["--workspace-lens", "1"]] {
        let choice = run_options(flags).privacy.lens.unwrap();
        #[cfg(target_os = "linux")]
        check_lens_session(&choice, false, false).unwrap();
        #[cfg(not(target_os = "linux"))]
        {
            let error = check_lens_session(&choice, false, false).unwrap_err().to_string();
            assert!(error.starts_with(flags[0]) && error.contains("Linux"), "{error}");
        }
        check_lens_session(&choice, false, true).unwrap();
    }
    let portal = run_options(&["--app-lens", "portal"]).privacy.lens.unwrap();
    let error = check_lens_session(&portal, false, false).unwrap_err().to_string();
    assert!(error.contains("--app-lens portal") && error.contains("ghost"), "{error}");
}

struct Lensed {
    privacy: SessionPrivacy,
    executor: DesktopCommandExecutor,
    capture: SessionCapture,
}

async fn lensed(flags: &[&str], windows: Vec<WindowInfo>) -> Lensed {
    let privacy = bind(flags, Ok(Desktop::with(windows))).await.unwrap();
    let config = ExecutorConfig {
        dry_run: true,
        display: display(),
        ghost: None,
        force_backend: None,
        privacy: Some(privacy.input(FPS)),
    };
    let executor = DesktopCommandExecutor::new(config, Arc::default()).unwrap();
    let lens = privacy.lens().cloned().map(|lens| (lens, executor.lens().unwrap()));
    let frames = vec![vec![200; (SIZE.0 * SIZE.1 * 4) as usize]; 4];
    let video = H264ScreenCapturer::from_rgba_frames(display(), frames, SIZE.0, FPS).unwrap();
    let provider = Arc::clone(&privacy.provider);
    let capture =
        SessionCapture::start(video, display(), false, (Arc::default(), None), provider, lens, &AtomicBool::new(false))
            .unwrap();
    Lensed { privacy, executor, capture }
}

#[tokio::test]
async fn the_capture_and_the_input_gate_share_the_lens_on_its_window() {
    let mut lensed = lensed(&["--app-lens", "org.example.Editor"], vec![editor()]).await;
    let slot = lensed.executor.lens().unwrap();
    let lens = slot.load().expect("the capture shows the lens");
    let (x, y, width, height) = EDITOR;
    assert_eq!(lens.transform().unwrap().rect(), WindowRect::new(x, y, width, height), "the first frame follows");
    let encoded = lens.encoded().unwrap();
    let frame = lensed.capture.frame(&AtomicBool::new(false)).unwrap();
    assert_eq!((frame.width, frame.height), (encoded.width, encoded.height), "the video is the lens");

    let executor = &lensed.executor;
    let run = async |line: &str| executor.execute("lens", &parse_dsl_line(line).unwrap()).await;
    let os = std::env::consts::OS;
    let inspect = format!("display={}x{} os={os} lens=active", encoded.width, encoded.height);
    assert_eq!(run("inspect").await.output, Some(inspect), "inspect reports the lens, not the display");
    let inside = run("click 0.5,0.5").await;
    assert!(inside.ok && inside.output.as_deref() == Some("dry-run"), "{inside:?}");
    let outside = run(&format!("click {},{}", encoded.width + 40, encoded.height + 40)).await;
    assert!(!outside.ok, "{outside:?}");
    assert!(
        lensed.executor.block_detail().label.as_deref() == Some("App Lens"),
        "{:?}",
        lensed.executor.block_detail()
    );

    let summary = privacy_summary(&lensed.privacy.provider.policy().load(), Some(&slot));
    let line = format!("app lens: one app, shown at {}x{}", encoded.width, encoded.height);
    assert_eq!(summary.last(), Some(&line));
    assert!(!summary.iter().any(|line| line.contains("Editor")), "{summary:?}");
}

#[tokio::test]
async fn the_session_follows_the_lens_for_as_long_as_it_runs() {
    let lensed = lensed(
        &["--workspace-lens", "1", "--lens-children"],
        vec![WindowInfo { workspace: Some("1".into()), ..editor() }],
    )
    .await;
    let following = tokio::time::timeout(Duration::from_millis(50), CommandRunner::follow_lens(&lensed.executor));
    assert!(following.await.is_err(), "an executor with a lens follows it until the session ends");
    let plain = dry_executor();
    tokio::time::timeout(Duration::from_millis(50), CommandRunner::follow_lens(&plain)).await.unwrap();

    let slot = lensed.executor.lens().unwrap();
    let lens = slot.load().unwrap();
    assert!(lens.scope().children);
    assert!(lens_summary(&lens).starts_with("app lens: one workspace with its child windows, shown at "));
    slot.pause(opendyv_platform::LensPause::WorkspaceHidden).unwrap();
    assert_eq!(
        lens_summary(&slot.load().unwrap()),
        "app lens: one workspace with its child windows, paused [LENS PAUSED: Workspace not shown]"
    );

    let portal = LensSlot::default();
    portal.show_portal_window(PictureSize { width: 640, height: 400 }).unwrap();
    assert_eq!(lens_summary(&portal.load().unwrap()), "app lens: a portal window, watch-only at 640x400");
    let notice = lens_notice(&SessionLens::Portal);
    assert!(
        notice.contains("watch-only") && notice.contains("lens_unanchored") && notice.contains("--ghost"),
        "{notice}"
    );
}

fn dry_executor() -> DesktopCommandExecutor {
    let config = ExecutorConfig { dry_run: true, display: display(), ghost: None, force_backend: None, privacy: None };
    DesktopCommandExecutor::new(config, Arc::default()).unwrap()
}

#[derive(Default)]
struct Following {
    runner: FakeRunner,
    started: AtomicBool,
    ended: Arc<AtomicBool>,
}

struct EndsOnDrop(Arc<AtomicBool>);

impl Drop for EndsOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl CommandRunner for Following {
    async fn execute_cancellable(
        &self,
        command_id: &str,
        cmd: &CommandBody,
        cancellation: Option<&watch::Receiver<bool>>,
    ) -> CommandExecutionResult {
        self.runner.execute_cancellable(command_id, cmd, cancellation).await
    }

    async fn cancel_owned_input(&self) {
        self.runner.cancel_owned_input().await;
    }

    async fn release_all(&self) -> Result<(), PlatformError> {
        self.runner.release_all().await
    }

    async fn follow_lens(&self) {
        let _ending = EndsOnDrop(Arc::clone(&self.ended));
        self.started.store(true, Ordering::SeqCst);
        std::future::pending::<()>().await;
    }
}

#[tokio::test]
async fn a_managed_session_follows_the_lens_until_it_ends() {
    let (_events, events) = mpsc::channel(1);
    let (mut session, _closed) = FakeSession::new(events);
    let (_frames, mut frame_rx) = mpsc::channel(1);
    let (_stdin, mut stdin_rx) = mpsc::channel(1);
    let (runner, overlay) = (Following::default(), OverlayState::new());
    let shutdown = async {
        while !runner.started.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
        assert!(!runner.ended.load(Ordering::SeqCst), "the follow runs while the session does");
    };
    let session = run_managed_session_with_audio(
        &mut session,
        &runner,
        &overlay,
        None,
        None,
        SessionAudio::disabled(),
        None,
        &mut frame_rx,
        &mut stdin_rx,
        EventLoopConfig::default(),
        shutdown,
    );
    tokio::time::timeout(Duration::from_secs(2), session).await.unwrap().unwrap();
    assert!(runner.ended.load(Ordering::SeqCst), "and stops with it");
}

#[test]
fn a_portal_lens_starts_no_desktop_overlay_window() {
    let desktop = SessionLens::Desktop(LensScope { target: LensTarget::Workspace("1".into()), children: false });
    assert!(desktop_overlay_wanted(true, None));
    assert!(desktop_overlay_wanted(true, Some(&desktop)));
    assert!(!desktop_overlay_wanted(true, Some(&SessionLens::Portal)));
    assert!(!desktop_overlay_wanted(false, None));
}

#[test]
fn a_portal_lens_opens_no_input_backend() {
    let lens = |request| LensChoice { request, children: false };
    let portal = lens(crate::privacy_args::LensRequest::Portal);
    let workspace = lens(crate::privacy_args::LensRequest::Workspace("1".into()));
    assert!(injects_nothing(false, Some(&portal)));
    assert!(!injects_nothing(false, Some(&workspace)));
    assert!(!injects_nothing(false, None));
    assert!(injects_nothing(true, None));
}

#[tokio::test]
async fn live_lens_switch_drops_queued_backlog_and_streams_curtain_then_first_safe_idr() {
    use opendyv_platform::{
        AppMatch, H264ScreenCapturer, PrivacyMaskProvider, PrivacyPolicy, PrivacyPolicyHandle, PrivacyProfile,
        WindowId, WindowInfo, WindowQuery, WindowRect, WindowSnapshotPublisher, WindowTrackingCapability,
    };

    let disp = DisplayInfo {
        id: 1,
        name: "TEST-1".into(),
        x: 0,
        y: 0,
        width: 640,
        height: 400,
        scale_factor: 1.0,
        is_primary: true,
    };
    let app_a = WindowInfo {
        id: WindowId(1),
        app_id: Some("org.example.AppA".into()),
        bounds: WindowRect::new(20, 20, 280, 200),
        z_index: 1,
        is_visible: true,
        is_focused: true,
        ..WindowInfo::default()
    };
    let app_b = WindowInfo {
        id: WindowId(2),
        app_id: Some("org.example.AppB".into()),
        bounds: WindowRect::new(320, 20, 280, 200),
        z_index: 2,
        is_visible: true,
        ..WindowInfo::default()
    };

    let windows = WindowSnapshotPublisher::new();
    let stop_feed = Arc::new(AtomicBool::new(false));
    let feed_flag = Arc::clone(&stop_feed);
    let win_pub = windows.clone();
    let w_a = app_a.clone();
    let w_b_state = Arc::new(std::sync::Mutex::new(app_b.clone()));
    let w_b_feed = Arc::clone(&w_b_state);
    let feeder = std::thread::spawn(move || {
        while !feed_flag.load(Ordering::Acquire) {
            let w_b = w_b_feed.lock().unwrap().clone();
            win_pub.publish_query(WindowQuery {
                taken_at: Instant::now(),
                capability: WindowTrackingCapability::Full,
                windows: vec![w_a.clone(), w_b],
                shown_workspaces: Vec::new(),
                focus_known: true,
                popups_known: true,
            });
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    std::thread::sleep(Duration::from_millis(15));

    let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, PrivacyPolicy::default()).unwrap();
    let provider = Arc::new(PrivacyMaskProvider::new(handle).with_windows(windows));
    let slot = Arc::clone(provider.lens());

    let frames = vec![[0x20, 0xCC, 0x40, 0xFF].repeat((disp.width * disp.height) as usize); 16];
    let mut capturer = H264ScreenCapturer::from_rgba_frames(disp.clone(), frames, disp.width, 10).unwrap();
    capturer.set_privacy(Arc::clone(&provider));
    capturer.set_lens(Arc::clone(&slot));

    let (frame_tx, mut frame_rx) = mpsc::channel(8);
    let mut video = SessionVideo::new(&mut frame_rx, &|_| {}).with_privacy(provider.health(), &|_| {});

    // 1. Desktop -> Lens A: buffer two full-desktop frames in `frame_tx`, then switch live to AppA.
    let desk1 = capturer.capture_and_encode().unwrap();
    let desk2 = capturer.capture_and_encode().unwrap();
    frame_tx.send(desk1).await.unwrap();
    frame_tx.send(desk2).await.unwrap();

    let scope_a =
        LensScope::from(LensTarget::App(AppMatch { app_id: Some("org.example.AppA".into()), ..AppMatch::default() }));
    let enc_a = H264ScreenCapturer::lens_encoded_dimensions(app_a.bounds, &disp, disp.width, 10).unwrap();
    let epoch_before_a = provider.health().protect_epoch();
    slot.switch_to(scope_a, app_a.bounds, enc_a).unwrap();
    assert!(provider.health().protect_epoch() > epoch_before_a);

    let lens_a_idr = capturer.capture_and_encode().unwrap();
    assert!(lens_a_idr.is_keyframe, "first post-switch Lens A frame must be an IDR");
    assert_eq!((lens_a_idr.width, lens_a_idr.height), (enc_a.width, enc_a.height));
    frame_tx.send(lens_a_idr).await.unwrap();

    // `SessionVideo` must drop both queued full-desktop frames and admit only the Lens A IDR.
    match video.next_activity().await {
        VideoActivity::Frame(admitted) => {
            assert_eq!((admitted.width, admitted.height), (enc_a.width, enc_a.height));
            assert!(admitted.is_keyframe);
            assert!(admitted.protect_epoch > epoch_before_a);
            provider.health().record_keyframe_written(admitted.protect_epoch);
        }
        other => panic!("expected Lens A IDR frame, got {:?}", std::mem::discriminant(&other)),
    }

    // 2. Lens A -> Lens B: buffer a Lens A frame, switch live to AppB, verify Lens A backlog is
    //    dropped and only the Lens B IDR is admitted.
    let stale_a = capturer.capture_and_encode().unwrap();
    frame_tx.send(stale_a).await.unwrap();

    let scope_b =
        LensScope::from(LensTarget::App(AppMatch { app_id: Some("org.example.AppB".into()), ..AppMatch::default() }));
    let enc_b = H264ScreenCapturer::lens_encoded_dimensions(app_b.bounds, &disp, disp.width, 10).unwrap();
    let epoch_before_b = provider.health().protect_epoch();
    slot.switch_to(scope_b, app_b.bounds, enc_b).unwrap();
    assert!(provider.health().protect_epoch() > epoch_before_b);

    let lens_b_idr = capturer.capture_and_encode().unwrap();
    assert!(lens_b_idr.is_keyframe, "first post-switch Lens B frame must be an IDR");
    frame_tx.send(lens_b_idr).await.unwrap();

    match video.next_activity().await {
        VideoActivity::Frame(admitted) => {
            assert!(admitted.is_keyframe);
            assert!(admitted.protect_epoch > epoch_before_b);
            provider.health().record_keyframe_written(admitted.protect_epoch);
        }
        other => panic!("expected Lens B IDR frame, got {:?}", std::mem::discriminant(&other)),
    }

    // 3. Lens B -> shrunk reshape: buffer a Lens B frame, reshape the lens to a smaller crop,
    //    verify `reshape` raises `protect_epoch` synchronously, drops the old-crop backlog, and
    //    only admits the reshaped IDR.
    let stale_before_reshape = capturer.capture_and_encode().unwrap();
    frame_tx.send(stale_before_reshape).await.unwrap();

    let shrunk_rect = WindowRect::new(340, 40, 200, 140);
    let shrunk_enc = H264ScreenCapturer::lens_encoded_dimensions(shrunk_rect, &disp, disp.width, 10).unwrap();
    w_b_state.lock().unwrap().bounds = shrunk_rect;
    std::thread::sleep(Duration::from_millis(20));
    let epoch_before_reshape = provider.health().protect_epoch();
    // Capturing invokes `follow_lens -> slot.reshape_from`, which must synchronously bump
    // `protect_epoch` so the queued old-crop frame is dropped by `SessionVideo`.
    let pre_clear_idr = capturer.capture_and_encode().unwrap();
    assert!(provider.health().protect_epoch() > epoch_before_reshape, "reshape must raise protect_epoch");
    assert!(pre_clear_idr.is_keyframe);
    // Also verify a frame already admitted by `next_activity` and staged via `start_write` is
    // dropped BEFORE `push_video_frame` is polled if a transition bumps `protect_epoch` meanwhile.
    let (_events_tx, events_rx) = mpsc::channel(1);
    let (fake_session, _closed) = FakeSession::new(events_rx);
    frame_tx.send(pre_clear_idr).await.unwrap();
    let admitted_before_clear = match video.next_activity().await {
        VideoActivity::Frame(f) => f,
        other => panic!("expected reshaped Lens B IDR frame, got {:?}", std::mem::discriminant(&other)),
    };
    assert_eq!((admitted_before_clear.width, admitted_before_clear.height), (shrunk_enc.width, shrunk_enc.height));
    assert!(admitted_before_clear.protect_epoch > epoch_before_reshape);
    video.start_write(&fake_session, admitted_before_clear);

    // 4. Lens B -> full desktop (`clear()`): transition while `pending_write` is staged-but-unpolled.
    //    `next_activity()` must drop the staged frame without writing it to `fake_session`, drop any
    //    queued backlog, and admit only the full-desktop IDR at the new epoch.
    let epoch_before_clear = provider.health().protect_epoch();
    slot.clear();
    assert!(provider.health().protect_epoch() > epoch_before_clear);

    let full_desk_idr = capturer.capture_and_encode().unwrap();
    assert!(full_desk_idr.is_keyframe, "first post-clear full-desktop frame must be an IDR");
    assert_eq!((full_desk_idr.width, full_desk_idr.height), (disp.width, disp.height));
    frame_tx.send(full_desk_idr).await.unwrap();

    match video.next_activity().await {
        VideoActivity::Frame(admitted) => {
            assert_eq!((admitted.width, admitted.height), (disp.width, disp.height));
            assert!(admitted.is_keyframe);
            assert!(admitted.protect_epoch > epoch_before_clear);
        }
        other => panic!("expected full-desktop IDR frame, got {:?}", std::mem::discriminant(&other)),
    }
    assert!(
        fake_session.sent_video.borrow().is_empty(),
        "staged pre-clear frame must never be written to transport after lens clear"
    );

    stop_feed.store(true, Ordering::Release);
    let _ = feeder.join();
}
