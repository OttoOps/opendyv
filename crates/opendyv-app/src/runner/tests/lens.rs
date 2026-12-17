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
        let error = check_lens_session(&choice, false, false).unwrap_err().to_string();
        assert!(error.starts_with(flags[0]) && error.contains(GHOST_WINDOWS), "{error}");
        check_lens_session(&choice, false, true).unwrap();
    }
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
