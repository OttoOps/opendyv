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
    let lens = privacy.lens().cloned().map(|lens| (lens, privacy.lens_source(), executor.lens().unwrap()));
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
        lensed.executor.block_detail().label.as_deref() == Some("App Lens, from flag"),
        "{:?}",
        lensed.executor.block_detail()
    );

    let summary = privacy_summary(&lensed.privacy.provider.policy().load(), Some(&slot));
    let line = format!("app lens: one app, from flag, shown at {}x{}", encoded.width, encoded.height);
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
    assert!(lens_summary(&lens).starts_with("app lens: one workspace with its child windows, from flag, shown at "));
    slot.pause(opendyv_platform::LensPause::WorkspaceHidden).unwrap();
    assert_eq!(
        lens_summary(&slot.load().unwrap()),
        "app lens: one workspace with its child windows, from flag, paused [LENS PAUSED: Workspace not shown]"
    );

    let portal = LensSlot::default();
    portal.show_portal_window(PictureSize { width: 640, height: 400 }).unwrap();
    assert_eq!(lens_summary(&portal.load().unwrap()), "app lens: a portal window, watch-only at 640x400");
    let notice = lens_notice(&SessionLens::Portal, Some(LensSource::Flag));
    assert!(
        notice.contains("from flag")
            && notice.contains("watch-only")
            && notice.contains("lens_unanchored")
            && notice.contains("--ghost"),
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

/// Waits until the snapshot the capturer follows puts window `id` at `bounds`.
fn wait_for_window_at(provider: &opendyv_platform::PrivacyMaskProvider, id: WindowId, bounds: WindowRect) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let seen = provider.latest_windows().and_then(|windows| windows.window(id).map(|window| window.bounds));
        if seen == Some(bounds) {
            return;
        }
        assert!(Instant::now() < deadline, "window {id:?} is at {seen:?}, not {bounds:?}");
        std::thread::sleep(Duration::from_millis(1));
    }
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

    let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, PrivacyPolicy::default()).unwrap();
    let provider = Arc::new(PrivacyMaskProvider::new(handle).with_windows(windows));
    wait_for_window_at(&provider, app_b.id, app_b.bounds);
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
    wait_for_window_at(&provider, app_b.id, shrunk_rect);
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

fn with_profile_lens(lens: opendyv_platform::ProfileLens) -> Preferences {
    let mut prefs = Preferences::default();
    prefs.profiles.insert(
        opendyv_platform::PrivacyProfile::Default,
        opendyv_platform::PrivacyPolicy { lens: Some(lens), ..Default::default() },
    );
    prefs
}

#[tokio::test]
async fn profile_lens_fails_closed_with_the_same_error_as_the_flag_before_any_frame() {
    use opendyv_platform::{LensAppField, ProfileLens};

    let cases: [(ProfileLens, &[&str]); 3] = [
        (
            ProfileLens::App { field: Some(LensAppField::AppId), value: "org.example.Editor".into(), children: false },
            &["--app-lens", "app_id=org.example.Editor"],
        ),
        (ProfileLens::Window { id: WindowId(7), children: false }, &["--app-lens", "7"]),
        (ProfileLens::Workspace { name: "2".into(), children: false }, &["--workspace-lens", "2"]),
    ];

    for (saved_lens, flag_args) in cases {
        let mut from_profile = run_options(&[]);
        from_profile.privacy.preferences = Some(with_profile_lens(saved_lens.clone()));
        let from_flag = run_options(flag_args);

        for make_tracker in [
            || Err("this desktop hides windows".to_owned()),
            || {
                Ok(Box::new(Desktop { capability: WindowTrackingCapability::IdentityOnly, windows: vec![editor()] })
                    as Box<dyn WindowTracker>)
            },
            || Ok(Desktop::with(Vec::new())),
        ] {
            let profile_err = SessionPrivacy::bind(&from_profile.privacy, make_tracker(), &display(), FPS)
                .await
                .err()
                .unwrap()
                .to_string();
            let flag_err = SessionPrivacy::bind(&from_flag.privacy, make_tracker(), &display(), FPS)
                .await
                .err()
                .unwrap()
                .to_string();
            assert_eq!(profile_err, flag_err, "profile lens refusal must match flag error for {saved_lens:?}");
            assert!(profile_err.contains("did not start"), "{profile_err}");
        }
    }

    // End-to-end session startup: refuses before signaling or sending any frame (no full-display fallback).
    let server = MockServer::start(MockConfig::default()).await.unwrap();
    let url = server.signaling_url();
    let app_lens = ProfileLens::App { field: None, value: "org.example.Editor".into(), children: false };

    let mut flag_opts = run_options(&["--app-lens", "org.example.Editor", "--signaling-url", &url]);
    flag_opts.privacy.no_tracker = Some("this desktop hides windows");
    let flag_err = run_with_hooks(flag_opts, async { Ok(test_creds()) }, None, std::future::pending())
        .await
        .unwrap_err()
        .to_string();

    let mut profile_opts = run_options(&["--signaling-url", &url]);
    profile_opts.privacy.preferences = Some(with_profile_lens(app_lens.clone()));
    profile_opts.privacy.no_tracker = Some("this desktop hides windows");
    let profile_err = run_with_hooks(profile_opts, async { Ok(test_creds()) }, None, std::future::pending())
        .await
        .unwrap_err()
        .to_string();

    assert_eq!(profile_err, flag_err, "session startup error must match the flag error");
    assert!(server.requests().is_empty(), "must refuse before signaling or sending any frame");

    // Profile lens with --no-video also fails closed before signaling with the same error as the flag.
    let mut no_video_opts = run_options(&["--no-video", "--signaling-url", &url]);
    no_video_opts.privacy.preferences = Some(with_profile_lens(app_lens));
    let err = run_with_hooks(no_video_opts, async { Ok(test_creds()) }, None, std::future::pending())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("--app-lens") && err.contains("needs video"), "{err}");
    assert!(server.requests().is_empty(), "must refuse before signaling");
    server.shutdown().await;

    // Portal lens saved in a profile binds without a tracker, reports profile source, and opens no input backend.
    let mut portal_opts = run_options(&[]);
    portal_opts.privacy.preferences = Some(with_profile_lens(ProfileLens::Portal));
    let bound = SessionPrivacy::bind(&portal_opts.privacy, Err("no tracker".into()), &display(), FPS).await.unwrap();
    assert_eq!(bound.lens(), Some(&SessionLens::Portal));
    assert_eq!(bound.lens_source(), Some(LensSource::Profile));
    let portal_choice = crate::privacy_args::LensChoice::from_profile(&ProfileLens::Portal);
    assert!(injects_nothing(false, Some(&portal_choice)));
    assert!(lens_notice(&SessionLens::Portal, Some(LensSource::Profile)).contains("from profile"));
}

#[tokio::test]
async fn exec_and_procedure_refuse_saved_profile_lens_instead_of_ignoring_it() {
    use opendyv_platform::{LensAppField, PrivacyPolicy, PrivacyProfile, ProfileLens};

    let lenses = [
        ProfileLens::App { field: Some(LensAppField::AppId), value: "org.example.Editor".into(), children: false },
        ProfileLens::Window { id: WindowId(7), children: false },
        ProfileLens::Workspace { name: "1".into(), children: false },
        ProfileLens::Portal,
    ];
    let windows = vec![WindowInfo { workspace: Some("1".into()), ..editor() }];

    for saved_lens in lenses {
        let mut opts = run_options(&[]);
        let mut prefs = with_profile_lens(saved_lens.clone());
        prefs.profiles.insert(PrivacyProfile::Strict, PrivacyPolicy::default());
        opts.privacy.preferences = Some(prefs.clone());

        // Refuses both when window tracking is available (preventing outside-lens input) and when unavailable.
        for tracker in [Ok(Desktop::with(windows.clone())), Err("this desktop hides windows".into())] {
            let err = SessionPrivacy::bind_for_exec(&opts.privacy, tracker, &display(), FPS).await.err().unwrap();
            assert!(
                err.to_string().contains("saved App Lens") && err.to_string().contains("opendyv exec"),
                "{saved_lens:?}: {err}"
            );
        }
        for tracker in [Ok(Desktop::with(windows.clone())), Err("this desktop hides windows".into())] {
            let err = SessionPrivacy::bind_for_procedure(&opts.privacy, tracker, &display(), FPS).await.err().unwrap();
            assert!(
                err.to_string().contains("saved App Lens") && err.to_string().contains("procedure"),
                "{saved_lens:?}: {err}"
            );
        }
        let err = SessionPrivacy::validate_procedure_options(&opts.privacy).unwrap_err();
        assert!(err.to_string().contains("saved App Lens"), "{saved_lens:?}: {err}");

        // Selecting a profile without a saved lens via --privacy-profile succeeds for both exec and procedure.
        let mut clean = run_options(&["--privacy-profile", "Strict"]);
        clean.privacy.preferences = Some(prefs);
        SessionPrivacy::bind_for_exec(&clean.privacy, Err("no tracker".into()), &display(), FPS).await.unwrap();
        SessionPrivacy::bind_for_procedure(&clean.privacy, Err("no tracker".into()), &display(), FPS).await.unwrap();
        SessionPrivacy::validate_procedure_options(&clean.privacy).unwrap();
    }
}

#[tokio::test]
async fn profile_lens_and_cli_override_report_their_source_in_audit_and_summary() {
    use opendyv_platform::ProfileLens;

    let windows = vec![WindowInfo { workspace: Some("1".into()), ..editor() }];
    let saved_lens = ProfileLens::App { field: None, value: "org.example.Editor".into(), children: false };

    // 1. Saved profile lens reports `from profile` in summary, startup notice, and audit block_detail.
    let mut profile_opts = run_options(&[]);
    profile_opts.privacy.preferences = Some(with_profile_lens(saved_lens.clone()));
    let privacy =
        SessionPrivacy::bind(&profile_opts.privacy, Ok(Desktop::with(windows.clone())), &display(), FPS).await.unwrap();
    assert_eq!(privacy.lens_source(), Some(LensSource::Profile));
    assert!(lens_notice(privacy.lens().unwrap(), privacy.lens_source()).starts_with("App Lens (from profile): "));

    let config = ExecutorConfig {
        dry_run: true,
        display: display(),
        ghost: None,
        force_backend: None,
        privacy: Some(privacy.input(FPS)),
    };
    let executor = DesktopCommandExecutor::new(config, Arc::default()).unwrap();
    let slot = executor.lens().unwrap();
    let lens = privacy.lens().cloned().map(|lens| (lens, privacy.lens_source(), Arc::clone(&slot)));
    let frames = vec![vec![200; (SIZE.0 * SIZE.1 * 4) as usize]; 4];
    let video = H264ScreenCapturer::from_rgba_frames(display(), frames, SIZE.0, FPS).unwrap();
    let _capture = SessionCapture::start(
        video,
        display(),
        false,
        (Arc::default(), None),
        Arc::clone(&privacy.provider),
        lens,
        &AtomicBool::new(false),
    )
    .unwrap();
    let encoded = slot.load().unwrap().encoded().unwrap();
    let outside = executor
        .execute(
            "lens-profile",
            &parse_dsl_line(&format!("click {},{}", encoded.width + 40, encoded.height + 40)).unwrap(),
        )
        .await;
    assert!(!outside.ok);
    let detail = executor.block_detail();
    assert_eq!(detail.label.as_deref(), Some("App Lens, from profile"));
    let audit = refusal_line(&CommandKind::Click, &outside, &detail).unwrap();
    assert_eq!(audit, "[privacy] refused click: outside_geofence (App Lens, from profile)");
    let summary = privacy_summary(&privacy.provider.policy().load(), Some(&slot));
    assert_eq!(
        summary.last(),
        Some(&format!("app lens: one app, from profile, shown at {}x{}", encoded.width, encoded.height))
    );
    assert!(!summary.iter().any(|line| line.contains("Editor")), "{summary:?}");

    // 2. CLI --workspace-lens overrides the saved profile's App lens, reports `from flag`, and keeps saved profile untouched.
    let mut override_opts = run_options(&["--workspace-lens", "1", "--lens-children"]);
    override_opts.privacy.preferences = Some(with_profile_lens(saved_lens.clone()));
    let privacy =
        SessionPrivacy::bind(&override_opts.privacy, Ok(Desktop::with(windows)), &display(), FPS).await.unwrap();
    assert_eq!(privacy.lens_source(), Some(LensSource::Flag));
    assert_eq!(privacy.provider.policy().load().persistent_policy().lens, Some(saved_lens));
    assert!(matches!(
        privacy.lens(),
        Some(SessionLens::Desktop(LensScope { target: LensTarget::Workspace(ws), children: true })) if ws == "1"
    ));
    let config = ExecutorConfig {
        dry_run: true,
        display: display(),
        ghost: None,
        force_backend: None,
        privacy: Some(privacy.input(FPS)),
    };
    let executor = DesktopCommandExecutor::new(config, Arc::default()).unwrap();
    let slot = executor.lens().unwrap();
    let lens = privacy.lens().cloned().map(|lens| (lens, privacy.lens_source(), Arc::clone(&slot)));
    let frames = vec![vec![200; (SIZE.0 * SIZE.1 * 4) as usize]; 4];
    let video = H264ScreenCapturer::from_rgba_frames(display(), frames, SIZE.0, FPS).unwrap();
    let _capture = SessionCapture::start(
        video,
        display(),
        false,
        (Arc::default(), None),
        Arc::clone(&privacy.provider),
        lens,
        &AtomicBool::new(false),
    )
    .unwrap();
    let encoded = slot.load().unwrap().encoded().unwrap();
    let outside = executor
        .execute(
            "lens-flag",
            &parse_dsl_line(&format!("click {},{}", encoded.width + 40, encoded.height + 40)).unwrap(),
        )
        .await;
    assert!(!outside.ok);
    let detail = executor.block_detail();
    assert_eq!(detail.label.as_deref(), Some("App Lens, from flag"));
    let audit = refusal_line(&CommandKind::Click, &outside, &detail).unwrap();
    assert_eq!(audit, "[privacy] refused click: outside_geofence (App Lens, from flag)");
    let summary = privacy_summary(&privacy.provider.policy().load(), Some(&slot));
    assert_eq!(
        summary.last(),
        Some(&format!(
            "app lens: one workspace with its child windows, from flag, shown at {}x{}",
            encoded.width, encoded.height
        ))
    );
}

#[tokio::test]
async fn deferred_launcher_policy_withholds_live_edits_until_initial_lens_is_installed() {
    use opendyv_platform::{LensAppField, ProfileLens};

    let saved_lens =
        ProfileLens::App { field: Some(LensAppField::AppId), value: "org.example.Editor".into(), children: false };
    let launcher_policy = Arc::new(std::sync::OnceLock::new());
    let mut opts = run_options(&[]);
    opts.privacy.preferences = Some(with_profile_lens(saved_lens));
    opts.privacy.launcher_policy = Some(Arc::clone(&launcher_policy));

    let meta = SessionBindMeta { defer_launcher_policy: true, ..SessionBindMeta::default() };
    let mut privacy =
        SessionPrivacy::bind_with_meta(&opts.privacy, Ok(Desktop::with(vec![editor()])), &display(), FPS, meta)
            .await
            .unwrap();
    assert!(
        launcher_policy.get().is_none(),
        "launcher policy must stay unpublished while startup capture has not yet installed the initial lens"
    );

    let slot = Arc::clone(privacy.provider.lens());
    let lens = privacy.lens().cloned().map(|lens| (lens, privacy.lens_source(), Arc::clone(&slot)));
    let frames = vec![vec![200; (SIZE.0 * SIZE.1 * 4) as usize]; 4];
    let video = H264ScreenCapturer::from_rgba_frames(display(), frames, SIZE.0, FPS).unwrap();
    let _capture = SessionCapture::start(
        video,
        display(),
        false,
        (Arc::default(), None),
        Arc::clone(&privacy.provider),
        lens,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(launcher_policy.get().is_none(), "launcher policy stays hidden until explicitly published after startup");

    privacy.publish_launcher_policy();
    let published = launcher_policy.get().expect("launcher policy must be published once initial lens is installed");
    assert_eq!(published.provider.lens().load().and_then(|l| l.source()), Some(LensSource::Profile));
}
