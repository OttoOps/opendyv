use std::collections::{BTreeMap, VecDeque};

use clap::Parser;
use opendyv_lab::mock::{MockConfig, MockServer};
use opendyv_platform::{
    AppMatch, AppRule, MaskSource, NormalizedRect, PolicyEdit, PolicyOrigin, PrivacyPolicy, PrivacyProfile, RegionKind,
    RegionMask, RevealFor, RevealTarget, RuleMode, RuleScope, Shield, SourceFault, WindowId, WindowInfo, WindowQuery,
    WindowRect, WindowTrackingCapability,
};

use super::*;
use crate::preferences::Preferences;

const SIZE: (u32, u32) = (320, 180);
const FPS: u32 = 4;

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

fn capturer(frames: usize, fps: u32) -> H264ScreenCapturer {
    let rgba = vec![200; (SIZE.0 * SIZE.1 * 4) as usize];
    H264ScreenCapturer::from_rgba_frames(display(), vec![rgba; frames], SIZE.0, fps).unwrap()
}

fn start(provider: Arc<PrivacyMaskProvider>, frames: usize) -> SessionCapture {
    let video = capturer(frames + 1, FPS);
    SessionCapture::start(video, display(), false, (Arc::default(), None), provider, None, &AtomicBool::new(false))
        .unwrap()
}

fn masking(policy: &PrivacyPolicyHandle) -> Arc<PrivacyMaskProvider> {
    Arc::new(PrivacyMaskProvider::new(policy.clone()))
}

fn left_half() -> RegionMask {
    RegionMask {
        id: "left".into(),
        label: "Left".into(),
        kind: RegionKind::Exclude,
        display: None,
        rect: NormalizedRect::new(0.0, 0.0, 0.5, 1.0).unwrap(),
        enabled: true,
        scope: RuleScope::Session,
    }
}

fn deny_vault(scope: RuleScope) -> AppRule {
    AppRule {
        enabled: true,
        id: "vault".into(),
        label: "Vault".into(),
        mode: RuleMode::Deny,
        matcher: AppMatch { app_id: Some("org.example.Vault".into()), ..AppMatch::default() },
        scope,
    }
}

fn no_windows(popups_known: bool) -> WindowQuery {
    WindowQuery {
        taken_at: Instant::now(),
        capability: WindowTrackingCapability::Full,
        windows: Vec::new(),
        shown_workspaces: Vec::new(),
        focus_known: true,
        popups_known,
    }
}

struct EmptyDesktop {
    popups_known: bool,
}

impl WindowTracker for EmptyDesktop {
    fn capability(&self) -> WindowTrackingCapability {
        WindowTrackingCapability::Full
    }

    fn query(&self) -> Result<WindowQuery, String> {
        Ok(no_windows(self.popups_known))
    }
}

struct Watched(Arc<AtomicBool>);

impl WindowTracker for Watched {
    fn capability(&self) -> WindowTrackingCapability {
        WindowTrackingCapability::Full
    }

    fn query(&self) -> Result<WindowQuery, String> {
        self.0.store(true, Ordering::Release);
        Ok(no_windows(true))
    }
}

fn default_profile(policy: PrivacyPolicy) -> PrivacyOptions {
    let profiles = BTreeMap::from([(PrivacyProfile::Default, policy)]);
    PrivacyOptions {
        preferences: Some(Preferences { active_profile: PrivacyProfile::Default, profiles }),
        ..PrivacyOptions::default()
    }
}

async fn write(video: &mut SessionVideo<'_>, session: &FakeSession) -> Result<()> {
    let VideoActivity::Frame(frame) = video.next_activity().await else { panic!("no frame to write") };
    video.start_write(session, frame);
    let VideoActivity::Written(result) = video.next_activity().await else { panic!("the write did not finish") };
    result
}

#[tokio::test]
async fn frames_from_an_older_epoch_are_dropped_and_never_written() {
    let policy = PrivacyPolicyHandle::default();
    let (mut session, _closed) = FakeSession::new(mpsc::channel(1).1);
    let sent = session.sent_video.subscribe();
    let (frames, mut frame_rx) = mpsc::channel(4);
    let mut video = SessionVideo::new(&mut frame_rx, &|_| {}).with_privacy(policy.health(), &|_| {});

    frames.send(numbered_frame(1)).await.unwrap();
    policy.update(PolicyEdit::AddRegion(left_half()), PolicyOrigin::Session).unwrap();
    let epoch = policy.health().protect_epoch();
    assert_eq!(epoch, 1);
    frames.send(EncodedVideoFrame { protect_epoch: epoch, ..numbered_frame(2) }).await.unwrap();
    write(&mut video, &session).await.unwrap();
    assert_eq!(*sent.borrow(), [2], "the frame queued before protection grew never left");
    assert_eq!(policy.health().keyframe_epoch(), epoch);

    policy
        .update(PolicyEdit::AddRegion(RegionMask { id: "more".into(), ..left_half() }), PolicyOrigin::Session)
        .unwrap();
    let epoch = policy.health().protect_epoch();
    frames.send(EncodedVideoFrame { protect_epoch: epoch, is_keyframe: false, ..numbered_frame(3) }).await.unwrap();
    write(&mut video, &session).await.unwrap();
    assert_eq!(policy.health().keyframe_epoch(), epoch - 1, "a P-frame records no keyframe");

    drop(video);
    session.fail_first_frame = true;
    let mut video = SessionVideo::new(&mut frame_rx, &|_| {}).with_privacy(policy.health(), &|_| {});
    frames.send(EncodedVideoFrame { protect_epoch: epoch, ..numbered_frame(4) }).await.unwrap();
    assert!(write(&mut video, &session).await.is_err());
    assert_eq!(policy.health().keyframe_epoch(), epoch - 1, "a failed write records no keyframe");
    assert_eq!(*sent.borrow(), [2, 3]);
}

#[tokio::test]
async fn the_probe_is_masked_and_a_written_keyframe_ends_forced_idrs() {
    let policy = PrivacyPolicyHandle::default();
    policy.update(PolicyEdit::AddRegion(left_half()), PolicyOrigin::Session).unwrap();
    let health = policy.health();
    let mut capture = start(masking(&policy), 3);

    let probe = health.frame_mask().expect("the probe frame went through the masker");
    let (width, height) = probe.mask.size();
    assert!(probe.mask.masks(0, 0) && probe.mask.masks(width / 4, height - 1));
    assert!(!probe.mask.masks(width - 1, 0));
    assert_eq!(probe.protect_epoch, health.protect_epoch());
    assert_eq!(health.keyframe_epoch(), 0, "the probe is never sent");

    let cancel = AtomicBool::new(false);
    let first = capture.frame(&cancel).unwrap();
    let unsent = capture.frame(&cancel).unwrap();
    assert!(first.is_keyframe && unsent.is_keyframe, "IDRs repeat until one at the current epoch is written");
    assert_eq!(unsent.protect_epoch, health.protect_epoch());

    let (session, _closed) = FakeSession::new(mpsc::channel(1).1);
    let (frames, mut frame_rx) = mpsc::channel(4);
    let mut video = SessionVideo::new(&mut frame_rx, &|_| {}).with_privacy(health, &|_| {});
    frames.send(unsent).await.unwrap();
    write(&mut video, &session).await.unwrap();
    assert_eq!(health.keyframe_epoch(), health.protect_epoch());
    assert!(!capture.frame(&cancel).unwrap().is_keyframe, "the masker stops forcing IDRs once one is written");
}

#[tokio::test]
async fn a_session_without_privacy_rules_encodes_and_sends_as_before() {
    const FRAMES: usize = 6;
    let cancel = AtomicBool::new(false);
    let mut unbound = capturer(FRAMES + 1, FPS);
    unbound.capture_and_encode().unwrap();
    unbound.request_keyframe();
    let before: Vec<bool> = (0..FRAMES).map(|_| unbound.capture_and_encode().unwrap().is_keyframe).collect();

    let policy = PrivacyPolicyHandle::default();
    let mut capture = start(masking(&policy), FRAMES);
    let encoded: Vec<EncodedVideoFrame> = (0..FRAMES).map(|_| capture.frame(&cancel).unwrap()).collect();
    assert_eq!(encoded.iter().map(|frame| frame.is_keyframe).collect::<Vec<_>>(), before);
    assert!(encoded.iter().all(|frame| frame.protect_epoch == 0));

    let (session, _closed) = FakeSession::new(mpsc::channel(1).1);
    let written = session.finished_video.subscribe();
    let (frames, mut frame_rx) = mpsc::channel(FRAMES);
    let mut video = SessionVideo::new(&mut frame_rx, &|_| {}).with_privacy(policy.health(), &|_| {});
    for frame in encoded {
        frames.send(frame).await.unwrap();
        write(&mut video, &session).await.unwrap();
    }
    assert_eq!(*written.borrow(), FRAMES);
    assert_eq!((policy.health().protect_epoch(), policy.health().fail_closed()), (0, None));
}

fn without_accessibility_bus() -> bool {
    const CHILD: &str = "OPENDYV_TEST_NO_ACCESSIBILITY";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", std::thread::current().name().unwrap()])
        .env(CHILD, "1")
        .env("DBUS_SESSION_BUS_ADDRESS", "invalid:")
        .status()
        .unwrap();
    assert!(status.success());
    false
}

#[tokio::test]
async fn fail_closed_frames_report_their_source_and_recovery() {
    if !without_accessibility_bus() {
        return;
    }
    let policy = PrivacyPolicyHandle::default();
    policy.update(PolicyEdit::SetShield(Shield::RedactSecretPatterns, true), PolicyOrigin::Session).unwrap();
    let mut capture = start(masking(&policy), 2);
    let cancel = AtomicBool::new(false);
    let failed = capture.frame(&cancel).unwrap();
    policy.update(PolicyEdit::SetShield(Shield::RedactSecretPatterns, false), PolicyOrigin::Session).unwrap();
    let recovered = capture.frame(&cancel).unwrap();
    assert_eq!(policy.health().fail_closed(), None, "the source recovered before either frame was sent");
    let (_events, events) = mpsc::channel(1);
    let (mut session, _closed) = FakeSession::new(events);
    let mut finished = session.finished_video.subscribe();
    let (frames, mut frame_rx) = mpsc::channel(4);
    let (_stdin, mut lines) = mpsc::channel(1);
    let (mut config, mut observed) = observed_config();
    config.privacy = Some(policy.clone());
    let controls = async {
        frames.send(failed).await.unwrap();
        frames.send(recovered).await.unwrap();
        finished.wait_for(|&count| count == 2).await.unwrap();
    };
    tokio::time::timeout(
        Duration::from_secs(5),
        run_event_loop_with_config(
            &mut session,
            &FakeRunner::default(),
            &OverlayState::new(),
            None,
            None,
            &mut frame_rx,
            &mut lines,
            config,
            controls,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let paused: Vec<_> = std::iter::from_fn(|| observed.try_recv().ok())
        .filter_map(|event| match event {
            SessionEvent::Privacy { paused, .. } => Some(paused),
            _ => None,
        })
        .collect();
    let missing = Unavailable { source: MaskSource::SecretPatterns, fault: SourceFault::Failed };
    assert_eq!(paused, [Some(missing), None]);
}

#[tokio::test]
async fn a_policy_missing_a_source_stops_before_signaling() {
    if !without_accessibility_bus() {
        return;
    }
    let server = MockServer::start(MockConfig::default()).await.unwrap();
    let url = server.signaling_url();
    let argv =
        ["opendyv", "run", "--dry-run", "--no-video", "--no-audio", "--no-ice-servers", "--signaling-url", &url, "go"];
    let crate::Commands::Run(args) = crate::Cli::try_parse_from(argv).unwrap().command else { unreachable!() };
    let mut opts = RunOptions::from(args);
    let cases = [
        (PrivacyProfile::Strict, "redact_secret_patterns", "secret scanning"),
        (PrivacyProfile::Coding, "redact_secret_patterns", "secret scanning"),
        #[cfg(not(target_os = "linux"))]
        (PrivacyProfile::SingleApp, "blank_on_screen_lock", "screen lock monitor"),
    ];
    for (profile, shield, source) in cases {
        opts.privacy.preferences = Some(Preferences { active_profile: profile, ..Preferences::default() });
        let error = run_with_hooks(opts.clone(), async { Ok(test_creds()) }, None, std::future::pending())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("did not start") && error.contains(shield) && error.contains(source), "{error}");
    }
    assert!(server.requests().is_empty(), "nothing reached signaling");
    server.shutdown().await;
}

#[tokio::test]
async fn window_rules_need_a_tracker_that_sees_what_they_protect() {
    let policy = PrivacyPolicy { app_rules: vec![deny_vault(RuleScope::Persistent)], ..PrivacyPolicy::default() };
    let profiles = BTreeMap::from([(PrivacyProfile::Default, policy)]);
    let mut options = PrivacyOptions {
        preferences: Some(Preferences { active_profile: PrivacyProfile::Default, profiles }),
        ..PrivacyOptions::default()
    };
    for reason in [GHOST_WINDOWS, "this desktop hides windows"] {
        let error =
            SessionPrivacy::bind(&options, Err(reason.into()), &display(), FPS).await.err().unwrap().to_string();
        assert!(error.contains("window positions") && error.contains(reason), "{error}");
    }

    let tracker: Box<dyn WindowTracker> = Box::new(EmptyDesktop { popups_known: true });
    let bound = SessionPrivacy::bind(&options, Ok(tracker), &display(), FPS).await.unwrap();
    assert!(bound.provider.check_sources(&display(), FPS).is_ok());
    drop(bound);

    let profile = options.preferences.as_mut().unwrap().profiles.get_mut(&PrivacyProfile::Default).unwrap();
    profile.shields.mask_notifications = true;
    let tracker: Box<dyn WindowTracker> = Box::new(EmptyDesktop { popups_known: false });
    let error = SessionPrivacy::bind(&options, Ok(tracker), &display(), FPS).await.err().unwrap().to_string();
    assert!(error.contains("notifications"), "{error}");
}

#[tokio::test]
async fn a_bracket_wait_cancelled_at_shutdown_is_not_a_fault() {
    let open = |cancel: &AtomicBool| {
        let policy = PrivacyPolicyHandle::default();
        policy.update(PolicyEdit::AddAppRule(deny_vault(RuleScope::Session)), PolicyOrigin::Session).unwrap();
        let windows = WindowSnapshotPublisher::new();
        windows.publish_query(no_windows(true));
        let provider = Arc::new(PrivacyMaskProvider::new(policy).with_windows(windows));
        SessionCapture::start(capturer(2, 1), display(), false, (Arc::default(), None), provider, None, cancel)
    };

    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    let waiting = thread::spawn(move || open(&flag).err());
    thread::sleep(Duration::from_millis(100));
    cancel.store(true, Ordering::Release);
    let error = waiting.join().unwrap().expect("the probe waits for a closing snapshot until cancelled");
    assert!(error.to_string().contains("cancelled"), "{error}");

    let (frame_tx, _frame_rx) = mpsc::channel(4);
    let (worker, ready) = CaptureHandle::spawn(Duration::from_millis(250), frame_tx, open).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    worker.stop_and_join().await.expect("shutdown during the wait is not a capture fault");
    assert!(ready.await.is_err(), "capture never became ready");
}

#[test]
fn the_window_refresh_reads_twice_per_frame_and_never_spins() {
    assert_eq!(window_refresh_period(FPS), Duration::from_millis(125));
    assert_eq!(window_refresh_period(u32::MAX), MIN_WINDOW_REFRESH);
}

struct Stamped(VecDeque<Option<Unavailable>>);

impl ScreenCapturer for Stamped {
    fn frame(&mut self, _: &AtomicBool) -> Result<EncodedVideoFrame, PlatformError> {
        Ok(EncodedVideoFrame { fail_closed: self.0.pop_front().flatten(), ..numbered_frame(1) })
    }

    fn stop(&mut self) {}
}

#[tokio::test]
async fn a_full_channel_never_drops_a_change_of_fail_closed_state() {
    let missing = Unavailable { source: MaskSource::PasswordFields, fault: SourceFault::Missing };
    let (frame_tx, mut frames) = mpsc::channel(1);
    frame_tx.try_send(numbered_frame(0)).unwrap();
    let capturer = Stamped(VecDeque::from([Some(missing), None]));
    let (worker, ready) = CaptureHandle::spawn(Duration::from_millis(5), frame_tx, move |_| Ok(capturer)).unwrap();
    ready.await.unwrap();
    worker.start();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut stamps = Vec::new();
    for _ in 0..3 {
        stamps.push(frames.recv().await.unwrap().fail_closed);
    }
    worker.stop_and_join().await.unwrap();
    assert_eq!(stamps, [None, Some(missing), None], "the failure and the recovery both reach the send path");
}

struct Keyed(VecDeque<bool>);

impl ScreenCapturer for Keyed {
    fn frame(&mut self, _: &AtomicBool) -> Result<EncodedVideoFrame, PlatformError> {
        Ok(EncodedVideoFrame { is_keyframe: self.0.pop_front().unwrap_or(false), ..numbered_frame(1) })
    }

    fn stop(&mut self) {}
}

#[tokio::test]
async fn a_full_channel_never_drops_a_keyframe() {
    let (frame_tx, mut frames) = mpsc::channel(1);
    frame_tx.try_send(EncodedVideoFrame { is_keyframe: false, ..numbered_frame(0) }).unwrap();
    let (worker, ready) =
        CaptureHandle::spawn(Duration::from_millis(5), frame_tx, move |_| Ok(Keyed(VecDeque::from([true])))).unwrap();
    ready.await.unwrap();
    worker.start();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut keys = Vec::new();
    for _ in 0..3 {
        keys.push(frames.recv().await.unwrap().is_keyframe);
    }
    worker.stop_and_join().await.unwrap();
    assert_eq!(keys, [false, true, false], "the keyframe waits for room in the queue");
}

#[tokio::test]
async fn a_shield_without_a_detector_refuses_before_any_window_is_read() {
    if !without_accessibility_bus() {
        return;
    }
    let mut policy = PrivacyPolicy { app_rules: vec![deny_vault(RuleScope::Persistent)], ..PrivacyPolicy::default() };
    policy.shields.redact_secret_patterns = true;
    let read = Arc::new(AtomicBool::new(false));
    let tracker: Box<dyn WindowTracker> = Box::new(Watched(Arc::clone(&read)));
    let error = SessionPrivacy::bind(&default_profile(policy), Ok(tracker), &display(), FPS).await.err().unwrap();
    assert!(error.to_string().contains("redact_secret_patterns"), "{error}");
    assert!(!read.load(Ordering::Acquire), "the refusal needed no window read");
}

#[tokio::test]
async fn unusable_preferences_stop_the_session_without_quoting_them() {
    let rules = vec![deny_vault(RuleScope::Persistent), deny_vault(RuleScope::Persistent)];
    let options = default_profile(PrivacyPolicy { app_rules: rules, ..PrivacyPolicy::default() });
    assert!(options.policy_handle().unwrap_err().to_string().contains("vault"), "the cause names the rule");
    let error = SessionPrivacy::bind(&options, Err(GHOST_WINDOWS.into()), &display(), FPS).await.err().unwrap();
    assert_eq!(error.to_string(), UNUSABLE_PREFERENCES);
}

struct Vault(Arc<AtomicBool>);

impl WindowTracker for Vault {
    fn capability(&self) -> WindowTrackingCapability {
        WindowTrackingCapability::Full
    }

    fn query(&self) -> Result<WindowQuery, String> {
        let vault = WindowInfo {
            id: WindowId(1),
            app_id: Some("org.example.Vault".into()),
            bounds: WindowRect::new(0, 0, SIZE.0, SIZE.1),
            is_visible: true,
            is_focused: self.0.load(Ordering::Acquire),
            ..WindowInfo::default()
        };
        Ok(WindowQuery { windows: vec![vault], ..no_windows(true) })
    }
}

#[tokio::test]
async fn a_session_that_needs_no_window_positions_still_learns_whether_focus_is_tracked() {
    let options = default_profile(PrivacyPolicy {
        regions: vec![RegionMask { scope: RuleScope::Persistent, ..left_half() }],
        ..PrivacyPolicy::default()
    });
    for (tracker, tracks) in [
        (Box::new(EmptyDesktop { popups_known: true }) as Box<dyn WindowTracker>, true),
        (Box::new(FocusUnknown), false),
    ] {
        let session = SessionPrivacy::bind(&options, Ok(tracker), &display(), FPS).await.unwrap();
        assert_eq!(session.input(FPS).provider.tracks_focus(), tracks);
    }
}

#[tokio::test]
async fn the_window_tracker_ends_a_focus_reveal_when_its_window_loses_focus() {
    let options = default_profile(PrivacyPolicy {
        app_rules: vec![deny_vault(RuleScope::Persistent)],
        ..PrivacyPolicy::default()
    });
    let focused = Arc::new(AtomicBool::new(true));
    let tracker = Box::new(Vault(Arc::clone(&focused)));
    let session = SessionPrivacy::bind(&options, Ok(tracker), &display(), FPS).await.unwrap();
    let provider = session.input(FPS).provider;
    let revealed = || !provider.reveals(&display(), FPS).is_empty();
    let revision = provider.reveal(RevealTarget::AppRule("vault".into()), RevealFor::WindowFocus).unwrap();
    let pinned = async {
        while provider.policy().load().revision() == revision {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), pinned).await.expect("the tracker saw the window take focus");
    assert!(revealed());

    let epoch = provider.health().protect_epoch();
    focused.store(false, Ordering::Release);
    let ended = async {
        while provider.health().protect_epoch() == epoch {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), ended).await.expect("the tracker ended the reveal");
    focused.store(true, Ordering::Release);
    tokio::time::sleep(window_refresh_period(FPS) * 3).await;
    assert!(!revealed(), "focus coming back reveals nothing");
}

struct Blind;

impl WindowTracker for Blind {
    fn capability(&self) -> WindowTrackingCapability {
        WindowTrackingCapability::Unavailable { reason: "this desktop hides windows".into() }
    }

    fn query(&self) -> Result<WindowQuery, String> {
        Ok(WindowQuery { capability: self.capability(), ..no_windows(false) })
    }
}

fn run_options(flags: &[&str], url: &str) -> RunOptions {
    let head = ["opendyv", "run", "--dry-run", "--no-video", "--no-audio", "--no-ice-servers", "--signaling-url", url];
    let argv = head.iter().chain(flags).chain(&["go"]).copied();
    let crate::Commands::Run(args) = crate::Cli::try_parse_from(argv).unwrap().command else { unreachable!() };
    let mut opts = RunOptions::from(args);
    opts.privacy.preferences = Some(Preferences::default());
    opts
}

const WINDOW_FLAGS: [(&[&str], &str); 4] = [
    (&["--deny-app", "org.example.Vault"], "window positions"),
    (&["--allow-title", "Editor*"], "window positions"),
    (&["--confirm-on-app-switch"], "confirm_on_app_switch"),
    (&["--confirm-on-terminal-type"], "confirm_on_terminal_type"),
];

#[tokio::test]
async fn window_flags_on_a_desktop_with_no_tracker_stop_before_signaling() {
    let server = MockServer::start(MockConfig::default()).await.unwrap();
    let url = server.signaling_url();
    for (flags, needs) in WINDOW_FLAGS {
        let mut opts = run_options(flags, &url);
        opts.privacy.no_tracker = Some("this desktop hides windows");
        let error = run_with_hooks(opts, async { Ok(test_creds()) }, None, std::future::pending())
            .await
            .unwrap_err()
            .to_string();
        let stopped = error.contains("did not start") && error.contains("this desktop hides windows");
        assert!(stopped && error.contains(needs), "{flags:?}: {error}");
    }
    assert!(server.requests().is_empty(), "nothing reached signaling");
    server.shutdown().await;
}

#[tokio::test]
async fn window_flags_on_an_unavailable_tracker_stop_at_startup() {
    for (flags, needs) in WINDOW_FLAGS {
        let opts = run_options(flags, "ws://127.0.0.1:9");
        let error =
            SessionPrivacy::bind(&opts.privacy, Ok(Box::new(Blind)), &display(), FPS).await.err().unwrap().to_string();
        assert!(error.contains("did not start") && error.contains(needs), "{flags:?}: {error}");
    }
    let opts = run_options(&["--mask-region", "0,0,0.5,0.5", "--deny-hotkeys", "ctrl+q"], "ws://127.0.0.1:9");
    SessionPrivacy::bind(&opts.privacy, Ok(Box::new(Blind)), &display(), FPS).await.unwrap();
    for (flags, _) in WINDOW_FLAGS {
        let opts = run_options(flags, "ws://127.0.0.1:9");
        let tracker = Box::new(EmptyDesktop { popups_known: true });
        SessionPrivacy::bind(&opts.privacy, Ok(tracker), &display(), FPS).await.unwrap();
    }
}

struct FocusUnknown;

impl WindowTracker for FocusUnknown {
    fn capability(&self) -> WindowTrackingCapability {
        WindowTrackingCapability::Full
    }

    fn query(&self) -> Result<WindowQuery, String> {
        Ok(WindowQuery { focus_known: false, ..no_windows(true) })
    }
}

#[tokio::test]
async fn confirmation_flags_on_a_tracker_that_cannot_see_focus_stop_at_startup() {
    for (flags, needs) in &WINDOW_FLAGS[2..] {
        let opts = run_options(flags, "ws://127.0.0.1:9");
        let error = SessionPrivacy::bind(&opts.privacy, Ok(Box::new(FocusUnknown)), &display(), FPS)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("did not start") && error.contains(needs), "{flags:?}: {error}");
    }
}

#[tokio::test]
async fn the_curtain_mutes_the_microphone_only_when_its_shield_is_on() {
    let mut pipeline = opendyv_platform::AudioCapturePipeline::new(48_000, 1).unwrap();

    let (_events, rx) = mpsc::channel(1);
    let (session, _closed) = FakeSession::new(rx);
    for shield in [true, false] {
        let mut policy = PrivacyPolicy::default();
        policy.shields.set(Shield::MuteMicOnCurtain, shield);
        let handle = default_profile(policy).policy_handle().unwrap();
        let (_mic, mic_rx) = mpsc::channel(1);
        let mut audio = SessionAudio::from_ready(None, mic_rx, None);
        audio.privacy = Some(handle.clone());
        let mut sends = |audio: &mut SessionAudio| {
            let frame = pipeline.push_interleaved_f32(&[0.0; 960]).unwrap().pop().unwrap();
            audio.handle_activity(&session, AudioActivity::Frame(frame));
            audio.pending_write.take().is_some()
        };
        assert!(sends(&mut audio));
        handle.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
        assert_eq!(sends(&mut audio), !shield);
        handle.update(PolicyEdit::SetCurtain(false), PolicyOrigin::Session).unwrap();
        assert!(sends(&mut audio));
        handle.update(PolicyEdit::SetShield(Shield::BlankOnScreenLock, true), PolicyOrigin::Session).unwrap();
        assert_eq!(sends(&mut audio), !shield, "a missing lock monitor fails closed without video");
    }
}

#[tokio::test]
async fn a_stalled_write_cannot_replay_muted_microphone_audio_on_resume() {
    let (session, _closed) = FakeSession::new(mpsc::channel(1).1);
    for mute in [true, false] {
        let policy = PrivacyPolicyHandle::default();
        policy.update(PolicyEdit::SetShield(Shield::MuteMicOnCurtain, mute), PolicyOrigin::Session).unwrap();
        let (mic, rx) = mpsc::channel(2);
        let mut audio = SessionAudio::from_ready(None, rx, None);
        audio.privacy = Some(policy.clone());
        audio.capture_open = true;
        let (finish, stalled) = tokio::sync::oneshot::channel();
        audio.pending_write = Some(Box::pin(async move {
            stalled.await.unwrap();
            Ok(())
        }));
        policy.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
        mic.try_send(EncodedAudioFrame::new("queued".into())).unwrap();
        policy.update(PolicyEdit::SetCurtain(false), PolicyOrigin::Session).unwrap();
        mic.try_send(EncodedAudioFrame::new("fresh".into())).unwrap();
        finish.send(()).unwrap();
        for expected in [!mute, true] {
            let activity = audio.next_activity().await;
            audio.handle_activity(&session, activity);
            assert_eq!(audio.pending_write.take().is_some(), expected);
        }
    }
}

#[test]
fn monitor_recovery_reports_the_latched_curtain_until_local_resume() {
    let (mut config, mut observed) = observed_config();
    let policy = PrivacyPolicyHandle::default();
    policy.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
    config.privacy = Some(policy);
    config.privacy_paused(None);
    assert!(matches!(observed.try_recv(), Ok(SessionEvent::Privacy { paused: None, curtain: true })));
    config.privacy_command("/curtain");
    assert!(matches!(observed.try_recv(), Ok(SessionEvent::Privacy { paused: None, curtain: false })));
}

#[tokio::test]
async fn cli_profiles_use_saved_spelling_and_refuse_unknown_names_before_input() {
    let mut opts = run_options(&["--privacy-profile", "team demo"], "ws://127.0.0.1:9");
    opts.privacy.preferences = Some(Preferences::default());
    let error = SessionPrivacy::bind(&opts.privacy, Err(GHOST_WINDOWS.into()), &display(), FPS).await.err().unwrap();
    assert!(error.to_string().contains("--privacy-profile: unknown privacy profile"), "{error}");

    let mut policy = PrivacyPolicy::default();
    policy.input_gates.confirm_on_app_switch = true;
    let name = PrivacyProfile::try_from("Team Demo".to_owned()).unwrap();
    opts.privacy.preferences.as_mut().unwrap().profiles.insert(name, policy.clone());
    let state = opts.privacy.policy_handle().unwrap().load();
    assert_eq!(state.active_profile().name(), "Team Demo");
    assert_eq!(state.persistent_policy(), &policy);
    assert!(state.is_locked(&opendyv_platform::PolicyLock::Profile));
}

#[tokio::test]
async fn a_flag_that_would_widen_the_profile_stops_the_session_naming_the_flag() {
    let mut opts = run_options(&["--allow-app", "org.example.Notes"], "ws://127.0.0.1:9");
    opts.privacy.preferences =
        Some(Preferences { active_profile: PrivacyProfile::SingleApp, ..Preferences::default() });
    let error = SessionPrivacy::bind(&opts.privacy, Err(GHOST_WINDOWS.into()), &display(), FPS).await.err().unwrap();
    let error = error.to_string();
    assert!(error.starts_with(UNUSABLE_FLAGS) && error.contains("--allow-app"), "{error}");
    assert!(error.ends_with(FLAGS_ONLY_RESTRICT), "{error}");
}

#[tokio::test]
async fn curtain_and_privacy_run_here_and_never_reach_the_service() {
    let policy = PolicyEdit::AddAppRule(deny_vault(RuleScope::Session));
    let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, PrivacyPolicy::default()).unwrap();
    handle.update(policy, PolicyOrigin::Session).unwrap();
    let (session, _closed) = FakeSession::new(mpsc::channel(1).1);
    let logs = Arc::<Mutex<Vec<String>>>::default();
    let sink = Arc::clone(&logs);
    let observe: Observer = Arc::new(move |event| {
        if let SessionEvent::Log(line) = event {
            sink.lock().unwrap().push(line);
        }
    });
    let config = EventLoopConfig {
        privacy: Some(handle.clone()),
        observe: Some(observe),
        quiet_stdout: true,
        ..Default::default()
    };
    let overlay = OverlayState::new();
    let mut curtain = Vec::new();
    for line in ["/privacy", " /curtain", "/curtain "] {
        assert!(!handle_stdin_line(&session, &overlay, None, StdinLine::now(line), &config).await);
        curtain.push(handle.load().curtain_active());
    }
    assert_eq!(curtain, [false, true, false]);
    assert!(session.sent_texts.lock().unwrap().is_empty(), "no line reached the service");
    assert!(session.sent_events.lock().unwrap().is_empty(), "no line reached the service");
    let logs = logs.lock().unwrap().clone();
    assert!(logs[0].contains("curtain down") && logs[0].contains("1 deny"), "{logs:?}");
    assert!(!logs.iter().any(|line| line.to_lowercase().contains("vault")), "/privacy names no rule: {logs:?}");
    assert!(logs[logs.len() - 2].starts_with("Curtain up") && logs[logs.len() - 1].starts_with("Curtain down"));

    let config = EventLoopConfig { quiet_stdout: true, ..Default::default() };
    assert!(!handle_stdin_line(&session, &overlay, None, StdinLine::now("/curtain"), &config).await);
    assert!(session.sent_texts.lock().unwrap().is_empty(), "with no policy the line is still kept here");
}

struct CurtainCycle {
    policy: PrivacyPolicyHandle,
    ran: Mutex<Vec<String>>,
}

impl CommandRunner for CurtainCycle {
    async fn execute_cancellable(
        &self,
        command_id: &str,
        _: &CommandBody,
        _: Option<&watch::Receiver<bool>>,
    ) -> CommandExecutionResult {
        self.ran.lock().unwrap().push(command_id.into());
        if command_id == "w1" {
            for up in [true, false] {
                self.policy.update(PolicyEdit::SetCurtain(up), PolicyOrigin::Session).unwrap();
            }
        }
        CommandExecutionResult { command_id: command_id.into(), ok: true, error: None, output: None, timing: None }
    }

    async fn cancel_owned_input(&self) {}

    async fn release_all(&self) -> Result<(), PlatformError> {
        Ok(())
    }
}

#[tokio::test]
async fn a_curtain_raised_and_lowered_during_a_batch_refuses_the_rest_of_it() {
    let policy = PrivacyPolicyHandle::default();
    let runner = CurtainCycle { policy: policy.clone(), ran: Mutex::default() };
    let (events, rx) = mpsc::channel(4);
    let (mut session, _closed) = FakeSession::new(rx);
    let (_frames, mut frame_rx) = mpsc::channel(1);
    let (_stdin, mut lines) = mpsc::channel(1);
    let config = EventLoopConfig { privacy: Some(policy), quiet_stdout: true, ..Default::default() };
    let updates = vec![
        ready_update("w1", parse_dsl_line("sleep 5000").unwrap()),
        ready_update("p1", parse_dsl_line("press s").unwrap()),
        ready_update("s1", CommandBody::empty(CommandKind::Stop)),
    ];
    events.send(ServerEvent::ComputerCommands { batch_seq: Some(1), updates }).await.unwrap();
    let overlay = OverlayState::new();
    run_event_loop_with_config(
        &mut session,
        &runner,
        &overlay,
        None,
        None,
        &mut frame_rx,
        &mut lines,
        config,
        std::future::pending(),
    )
    .await
    .unwrap();
    assert_eq!(*runner.ran.lock().unwrap(), ["w1", "s1"], "the press issued before the curtain never runs");
    let sent = session.sent_results.lock().unwrap();
    let press = &sent[0].1[1];
    assert!(!press.ok && press.error.as_deref().is_some_and(|error| error.ends_with("curtain_active")), "{press:?}");
}
