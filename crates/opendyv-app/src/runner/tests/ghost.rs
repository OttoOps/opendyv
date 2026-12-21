use super::*;
use clap::Parser;
use opendyv_platform::{ReadinessStatus, probe_ghost_readiness};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

const WAIT: Duration = Duration::from_secs(15);

fn options(server: &MockServer, size: Option<&str>) -> RunOptions {
    let url = server.signaling_url();
    let mut argv =
        vec!["opendyv", "run", "--ghost", "--no-audio", "--no-ice-servers", "--signaling-url", &url, "inspect"];
    if let Some(size) = size {
        argv.extend(["--ghost-size", size]);
    }
    let args = crate::Cli::try_parse_from(argv).unwrap();
    let crate::Commands::Run(args) = args.command else { unreachable!() };
    args.into()
}

#[test]
fn failed_cleanup_surfaces_alongside_the_session_result() {
    let failed = || Err(PlatformError::Ghost("could not remove runtime directory".into()));
    assert!(finish_ghost(Ok(()), failed()).unwrap_err().to_string().contains("runtime directory"));
    let error = finish_ghost(Err(anyhow!("launch failed")), failed()).unwrap_err().to_string();
    assert!(error.contains("launch failed") && error.contains("runtime directory"));
}

#[test]
fn ghost_lifecycle_leaves_the_runtime_free_to_poll_siblings() {
    async fn queued<F: Future>(operation: F) -> (Pin<Box<F>>, std::sync::mpsc::Sender<()>) {
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || blocked.recv_timeout(WAIT));
        let mut operation = Box::pin(operation);
        tokio::select! {
            biased;
            _ = &mut operation => panic!("ghost lifecycle completed inline while the blocking pool was busy"),
            _ = std::future::ready(()) => {}
        }
        (operation, release)
    }

    async fn yields<T>(operation: impl Future<Output = T>) -> T {
        let (operation, release) = queued(operation).await;
        release.send(()).unwrap();
        operation.await
    }

    let runtime = tokio::runtime::Builder::new_current_thread().max_blocking_threads(1).enable_all().build().unwrap();
    runtime.block_on(async {
        let started = yields(SessionGhost::start((480, 320), true, false)).await;
        if probe_ghost_readiness().check.status != ReadinessStatus::Ready {
            assert!(started.is_err());
            return;
        }
        let mut ghost = started.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("opendyv-lab");
        fs::write(&app, "#!/bin/sh\ntouch \"$1\"\nexec sleep 60\n").unwrap();
        fs::set_permissions(&app, fs::Permissions::from_mode(0o700)).unwrap();
        let args = |name| Box::new([app.display().to_string(), dir.path().join(name).display().to_string()]);
        yields(ghost.launch(args("started"))).await.unwrap();
        yields(ghost.stop()).await.unwrap();
        assert!(dir.path().join("started").exists());

        let mut ghost = SessionGhost::start((480, 320), true, false).await.unwrap();
        let runtime = ghost.target().wayland_socket().parent().unwrap().to_owned();
        let (launch, release) = queued(ghost.launch(args("cancelled"))).await;
        drop(launch);
        drop(ghost);
        release.send(()).unwrap();
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        assert!(!runtime.exists());
        assert!(!dir.path().join("cancelled").exists());
    });
}

struct ConcurrentSession {
    peer: MockPeer,
    server: MockServer,
    policy: crate::preferences::LauncherSlot,
    preview: GhostPreview,
    marker: PathBuf,
    input: mpsc::Sender<StdinLine>,
    run: tokio::task::JoinHandle<Result<()>>,
}

#[tokio::test]
async fn concurrent_ghosts_route_video_and_keys_to_independent_peers() {
    if probe_ghost_readiness().check.status != ReadinessStatus::Ready {
        return;
    }
    let local = tokio::task::LocalSet::new();
    tokio::time::timeout(WAIT * 2, local.run_until(concurrent_sessions())).await.unwrap();
}

async fn concurrent_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("opendyv-lab");
    fs::write(
        &app,
        r#"#!/bin/sh
set -eu
swaymsg -s "$XDG_RUNTIME_DIR"/sway-ipc.*.sock 'bindsym F1 workspace 11; bindsym F2 workspace 12; bindsym F3 workspace 13'
printf %s "$XDG_RUNTIME_DIR" > "$1"
exec sleep 60
"#,
    )
    .unwrap();
    fs::set_permissions(&app, fs::Permissions::from_mode(0o700)).unwrap();
    let mut sessions = Vec::new();
    let mut template = None;
    for (index, width) in [480, 512, 544].into_iter().enumerate() {
        let peer = MockPeer::inspecting_frames(Arc::new(move |frame| {
            ensure!((frame.width, frame.height) == (width, 320), "foreign ghost frame");
            Ok(())
        }));
        let server =
            MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();
        let mut opts = template.get_or_insert_with(|| options(&server, Some("480x320"))).clone();
        opts.signaling_url = Some(server.signaling_url());
        let policy = Arc::new(std::sync::OnceLock::new());
        opts.privacy.launcher_policy = Some(policy.clone());
        let ghost = opts.ghost.as_mut().unwrap();
        ghost.size.0 = width as u32;
        let preview = ghost.preview.clone();
        let marker = dir.path().join(index.to_string());
        ghost.launch.push(Box::new([app.display().to_string(), marker.display().to_string()]));
        let (tx, input) = mpsc::channel(1);
        let hooks = SessionHooks {
            confirm: None,
            quiet_stdout: true,
            overlay: Arc::default(),
            input,
            observe: Arc::new(|_| {}),
        };
        let run = tokio::task::spawn_local(run_with_hooks(
            opts,
            async { Ok(synthetic_creds()) },
            Some(hooks),
            std::future::pending(),
        ));
        sessions.push(ConcurrentSession { peer, server, policy, preview, marker, input: tx, run });
    }
    let mut runtimes = HashSet::new();
    for (index, session) in sessions.iter().enumerate() {
        let ConcurrentSession { peer, preview, marker, run, .. } = session;
        let seen = peer.wait_until(WAIT, |o| o.video.iter().any(|v| v.frames > 0)).await.unwrap();
        assert!(!run.is_finished());
        assert_eq!(seen.video[0].dimensions, Some((480 + index * 32, 320)));
        assert_eq!(preview.latest().unwrap().width, 480 + index as u32 * 32);
        let runtime = PathBuf::from(fs::read_to_string(marker).unwrap());
        assert!(runtime.join("bus").exists() && runtime.join("eis").exists());
        assert!(runtimes.insert(runtime));
    }
    for (index, session) in sessions.iter().enumerate() {
        let peer = &session.peer;
        let key = format!("press F{}", index + 1);
        peer.act(vec![PeerAction::commands(1, vec![ready_update("key", parse_dsl_line(&key).unwrap())])])
            .await
            .unwrap();
        let seen = peer.wait_until(WAIT, |o| !o.command_result_messages.is_empty()).await.unwrap();
        let result: serde_json::Value = serde_json::from_slice(&seen.command_result_messages[0]).unwrap();
        assert_eq!(result["results"][0]["status"], "succeeded", "{result}");
        let target = session.policy.get().unwrap();
        target.set_watching_windows(true);
        let workspace = (11 + index).to_string();
        while !target
            .provider
            .latest_windows()
            .is_some_and(|s| s.shown_workspaces().iter().any(|w| w.name == workspace))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        target.set_watching_windows(false);
        for (other, sibling) in sessions.iter().enumerate() {
            let policy = sibling.policy.get().unwrap();
            let expected = if other <= index { 11 + other } else { 1 }.to_string();
            let after = Instant::now();
            policy.wake_windows();
            loop {
                if let Some(snapshot) = policy.provider.latest_windows()
                    && snapshot.taken_at() >= after
                {
                    assert_eq!(snapshot.shown_workspaces().len(), 1, "{snapshot:?}");
                    assert_eq!(snapshot.shown_workspaces()[0].name, expected);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }
    for ConcurrentSession { peer, server, marker, input, run, .. } in sessions {
        let runtime = PathBuf::from(fs::read_to_string(marker).unwrap());
        assert!(runtime.exists());
        input.send(StdinLine::now("/quit")).await.unwrap();
        run.await.unwrap().unwrap();
        assert!(!runtime.exists());
        peer.shutdown().await;
        server.shutdown().await;
        for track in peer.observation().video {
            assert_eq!(track.error_count, 0, "{:?}", track.errors);
        }
    }
}

#[tokio::test]
async fn failed_launch_never_connects() {
    if probe_ghost_readiness().check.status != ReadinessStatus::Ready {
        return;
    }
    let server = MockServer::start(MockConfig::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    for (name, script, expected) in [
        ("start-browser", "#!/bin/sh\nexit 0\n", "launch a supported browser or editor directly"),
        ("firefox", "#!/nonexistent-ghost-interpreter\n", "exit status 127"),
        ("code", "#!/bin/sh\nexit 42\n", "exit status 42"),
    ] {
        let path = dir.path().join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        let mut opts = options(&server, Some("640x400"));
        opts.ghost.as_mut().unwrap().launch = vec![Box::new([path.display().to_string()])];
        let err =
            run_with_hooks(opts, async { Ok(synthetic_creds()) }, None, std::future::pending()).await.unwrap_err();
        let message = err.to_string();
        assert!(message.contains("--launch #1 failed") && message.contains(expected), "{message}");
        assert!(server.requests().is_empty());
    }
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ghost_lives_through_input_and_video_then_stops_on_every_exit() {
    if probe_ghost_readiness().check.status != ReadinessStatus::Ready {
        return;
    }
    for (exit, size, video) in [
        ("stop", None, (1204, 752)),
        ("quit", Some("1280x720"), (1280, 720)),
        ("cancel", Some("640x400"), (640, 400)),
        ("error", Some("640x400"), (640, 400)),
        ("drop", Some("640x400"), (640, 400)),
    ] {
        tokio::time::timeout(WAIT, session(exit, size, video))
            .await
            .unwrap_or_else(|_| panic!("timeout during {exit}"));
    }
}

async fn session(exit: &str, size: Option<&str>, video: (usize, usize)) {
    let peer = MockPeer::new();
    let server =
        MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();
    let mut opts = options(&server, size);
    let dry = exit == "quit";
    opts.dry_run = dry;
    let launcher_policy = Arc::new(std::sync::OnceLock::new());
    opts.privacy.launcher_policy = Some(Arc::clone(&launcher_policy));
    let ghost = opts.ghost.as_mut().unwrap();
    let desktop = ghost.size;
    let preview = ghost.preview.clone();
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("firefox");
    fs::write(
        &app,
        r#"#!/bin/sh
printf '%s' "$XDG_RUNTIME_DIR" > "$4"
exec sleep 60
"#,
    )
    .unwrap();
    fs::set_permissions(&app, fs::Permissions::from_mode(0o700)).unwrap();
    for name in ["first", "second app"] {
        ghost.launch.push(Box::new([app.display().to_string(), dir.path().join(name).display().to_string()]));
    }
    let (tx, input) = mpsc::channel(1);
    let (cancel, stopped) = oneshot::channel();
    let (events, mut observed) = mpsc::unbounded_channel();
    let hooks = SessionHooks {
        confirm: None,
        quiet_stdout: false,
        overlay: Arc::default(),
        input,
        observe: Arc::new(move |e| events.send(e).unwrap()),
    };
    let mut run = Box::pin(run_with_hooks(opts, async { Ok(synthetic_creds()) }, Some(hooks), async {
        stopped.await.unwrap();
        ShutdownReason::ExplicitQuit
    }));
    let exercise = async {
        let Some(SessionEvent::ScreenOverlay { state: ScreenOverlay::Ghost, line }) = observed.recv().await else {
            panic!()
        };
        assert_eq!(line, "Annotations stay off your screen (ghost desktop); only the shared video shows them");
        let Some(SessionEvent::Target { width, height, backend }) = observed.recv().await else { panic!() };
        assert_eq!((width, height), desktop);
        assert_eq!(backend, if dry { InputBackendKind::DryRun } else { InputBackendKind::LinuxGhost });
        assert!(matches!(peer.wait_for_received(1, WAIT).await.unwrap(),
            ClientEvent::InputTextAppend { text, .. } if text == "inspect"));
        let decoded = peer.wait_until(WAIT, |o| o.video.iter().any(|v| v.dimensions.is_some())).await.unwrap();
        assert_eq!(decoded.video.iter().find_map(|v| v.dimensions), Some(video));
        let frame = preview.latest().unwrap();
        assert_eq!((frame.width, frame.height), desktop);
        let bound = launcher_policy.get().expect("ghost session binds launcher policy");
        assert!(bound.is_ghost);
        assert_eq!(bound.window_source, Some(opendyv_platform::WindowSource::Sway));
        assert!(bound.provider.latest_windows().is_some(), "ghost session exposes live Sway window tracking");
        let runtime = PathBuf::from(fs::read_to_string(dir.path().join("first")).unwrap());
        assert_eq!(runtime, PathBuf::from(fs::read_to_string(dir.path().join("second app")).unwrap()));
        assert!(runtime.join("bus").exists());
        assert_eq!(runtime.join("eis").exists(), !dry);
        peer.act(vec![PeerAction::commands(1, vec![ready_update("move", parse_dsl_line("move 10,20").unwrap())])])
            .await
            .unwrap();
        peer.wait_until(WAIT, |o| !o.command_result_messages.is_empty()).await.unwrap();
        while let Some(event) = observed.recv().await {
            if let SessionEvent::CommandResult { ok, .. } = event {
                assert!(ok);
                break;
            }
        }
        runtime
    };
    let runtime = tokio::select! {
        result = &mut run => panic!("early exit during {exit}: {result:?}"),
        runtime = exercise => runtime,
    };
    match exit {
        "quit" => tx.send(StdinLine::now("/quit")).await.unwrap(),
        "cancel" => cancel.send(()).unwrap(),
        "error" => peer.act(vec![PeerAction::error("fatal", "synthetic failure")]).await.unwrap(),
        "stop" => peer
            .act(vec![PeerAction::commands(2, vec![ready_update("stop", CommandBody::empty(CommandKind::Stop))])])
            .await
            .unwrap(),
        "drop" => {}
        _ => unreachable!(),
    }
    if exit != "drop" {
        let result = (&mut run).await;
        assert_eq!(result.is_err(), exit == "error", "{exit}: {result:?}");
    }
    drop(run);
    if exit == "drop" {
        while runtime.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    assert!(!runtime.exists(), "ghost survived {exit}");
    peer.shutdown().await;
    server.shutdown().await;
}

#[tokio::test]
async fn ghost_session_privacy_isolates_launcher_masks_and_dbus() {
    use crate::preferences::{LauncherMasks, Preferences, PrivacyOptions};
    use opendyv_platform::{
        DisplayInfo, NormalizedRect, PolicyEdit, PolicyOrigin, PrivacyProfile, RegionKind, RegionMask, RuleScope,
        Shield,
    };

    let display = DisplayInfo {
        id: 1,
        name: "HEADLESS-1".into(),
        x: 0,
        y: 0,
        width: 640,
        height: 400,
        scale_factor: 1.0,
        is_primary: true,
    };
    let masks = Arc::new(LauncherMasks::default());
    let region = RegionMask {
        id: "launcher-zone".into(),
        label: "Launcher zone".into(),
        kind: RegionKind::Exclude,
        display: None,
        rect: NormalizedRect::new(0.0, 0.0, 0.5, 0.5).unwrap(),
        enabled: true,
        scope: RuleScope::Session,
    };
    let launcher_handle = Preferences::default().policy_handle(&Default::default()).unwrap();
    launcher_handle.update(PolicyEdit::AddRegion(region.clone()), PolicyOrigin::Session).unwrap();
    masks.follow(&launcher_handle.load(), Some("launcher-zone"));

    let dir = tempfile::tempdir().unwrap();
    let missing_ghost_bus = format!("unix:path={}/missing-ghost-bus", dir.path().display());
    let mut prefs = Preferences::default();
    prefs.profiles.entry(PrivacyProfile::Default).or_default().shields.mask_password_fields = true;

    let options = PrivacyOptions {
        preferences: Some(prefs),
        launcher_masks: Some(Arc::clone(&masks)),
        ..PrivacyOptions::default()
    };
    let make_meta = || SessionBindMeta {
        max_width: 640,
        video_enabled: true,
        is_ghost: true,
        ghost_dbus: Some(missing_ghost_bus.clone()),
        cli_lens_locked: false,
        ..SessionBindMeta::default()
    };
    let tracker: Result<Box<dyn WindowTracker>, String> = Err("no tracker".into());
    // 1. Missing ghost D-Bus fails closed at session bind time when password shield is enabled,
    //    proving ghost sessions never fall back to the host's $DBUS_SESSION_BUS_ADDRESS.
    let err = SessionPrivacy::bind_with_meta(&options, tracker, &display, 4, make_meta()).await.err().unwrap();
    assert!(
        err.to_string().contains(Shield::MaskPasswordFields.name()),
        "missing ghost AT-SPI2 bus must refuse to start with password shield: {err}"
    );

    // 2. Without password shield, ghost session binds cleanly and inherits launcher session-only
    //    region masks without sharing host desktop screen guards.
    let mut clean_prefs = Preferences::default();
    clean_prefs.profiles.entry(PrivacyProfile::Default).or_default().shields.mask_password_fields = false;
    let clean_options = PrivacyOptions {
        preferences: Some(clean_prefs),
        launcher_masks: Some(Arc::clone(&masks)),
        ..PrivacyOptions::default()
    };
    let privacy = SessionPrivacy::bind_with_meta(&clean_options, Err("no tracker".into()), &display, 4, make_meta())
        .await
        .unwrap();
    let state = privacy.provider().policy().load();
    assert!(
        state.policy().regions.iter().any(|r| r.id == "launcher-zone"),
        "ghost session must inherit launcher session-only region masks"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_ghost_session_enforces_regions_workspace_lens_curtain_and_post_redaction_preview() {
    if probe_ghost_readiness().check.status != ReadinessStatus::Ready {
        return;
    }
    let peer = MockPeer::new();
    let server =
        MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();
    let url = server.signaling_url();
    let args = crate::Cli::try_parse_from([
        "opendyv",
        "run",
        "--ghost",
        "--ghost-size",
        "640x400",
        "--dry-run",
        "--no-audio",
        "--no-ice-servers",
        "--signaling-url",
        &url,
        "--mask-region",
        "0,0,0.5,0.5",
        "--workspace-lens",
        "1",
        "inspect",
    ])
    .unwrap();
    let crate::Commands::Run(args) = args.command else { unreachable!() };
    let mut opts: RunOptions = args.into();
    let launcher_policy = Arc::new(std::sync::OnceLock::new());
    opts.privacy.launcher_policy = Some(Arc::clone(&launcher_policy));
    let preview = opts.ghost.as_ref().unwrap().preview.clone();
    let (tx, input) = mpsc::channel(4);
    let (_cancel, stopped) = oneshot::channel::<()>();
    let (events, mut observed) = mpsc::unbounded_channel();
    let hooks = SessionHooks {
        confirm: None,
        quiet_stdout: false,
        overlay: Arc::default(),
        input,
        observe: Arc::new(move |e| {
            let _ = events.send(e);
        }),
    };
    let mut run = Box::pin(run_with_hooks(opts, async { Ok(synthetic_creds()) }, Some(hooks), async {
        let _ = stopped.await;
        ShutdownReason::ExplicitQuit
    }));
    let exercise = async {
        peer.wait_until(WAIT, |o| o.video.iter().any(|v| v.dimensions.is_some())).await.unwrap();
        let bound = launcher_policy.get().expect("ghost session binds launcher policy");
        assert!(bound.is_ghost);
        assert_eq!(bound.window_source, Some(opendyv_platform::WindowSource::Sway));
        assert!(bound.provider.lens().load().is_some(), "--workspace-lens 1 must be active on ghost");
        let frame = preview.latest().expect("ghost preview must publish post-redaction frame");
        assert_eq!((frame.width, frame.height), (640, 400));
        // Top-left corner lies inside the excluded `--mask-region 0,0,0.5,0.5` and must be masked black.
        assert_eq!(
            &frame.rgba[0..4],
            &[0, 0, 0, 255],
            "masked region top-left corner must be redacted in GhostPreview"
        );

        let parse_result = |raw: &[u8]| -> serde_json::Value {
            let msg: serde_json::Value = serde_json::from_slice(raw).expect("valid command results JSON");
            assert_eq!(msg["type"], "computer.command.results");
            msg["results"][0].clone()
        };

        // 1. Clicking inside the masked region (0..320, 0..200) must be blocked by policy.
        peer.act(vec![PeerAction::commands(1, vec![ready_update("masked", parse_dsl_line("click 100,100").unwrap())])])
            .await
            .unwrap();
        let res1 = peer.wait_until(WAIT, |o| !o.command_result_messages.is_empty()).await.unwrap();
        let r1 = parse_result(&res1.command_result_messages[0]);
        assert_eq!(r1["command_id"], "masked");
        assert_eq!(r1["status"], "failed");
        assert_eq!(r1["code"], "masked_region");

        // 2. Clicking outside the masked region (480, 300) succeeds.
        peer.act(vec![PeerAction::commands(2, vec![ready_update("ok", parse_dsl_line("click 480,300").unwrap())])])
            .await
            .unwrap();
        let res2 = peer.wait_until(WAIT, |o| o.command_result_messages.len() >= 2).await.unwrap();
        let r2 = parse_result(&res2.command_result_messages[1]);
        assert_eq!(r2["command_id"], "ok");
        assert_eq!(r2["status"], "succeeded");
        assert!(r2["code"].is_null());

        // 3. Live takeover pauses agent input on the running session (wire code `input_failed`,
        //    local error mentions takeover); hand-back resumes after fresh post-settle snapshot
        //    + IDR keyframe write complete.
        bound.provider.begin_takeover();
        assert!(bound.provider.is_takeover_active());
        peer.act(vec![PeerAction::commands(3, vec![ready_update("tk", parse_dsl_line("click 480,300").unwrap())])])
            .await
            .unwrap();
        let res3 = peer.wait_until(WAIT, |o| o.command_result_messages.len() >= 3).await.unwrap();
        let r3 = parse_result(&res3.command_result_messages[2]);
        assert_eq!(r3["command_id"], "tk");
        assert_eq!(r3["status"], "failed");
        assert_eq!(r3["code"], "input_failed");
        let mut saw_local_takeover = false;
        while let Ok(Some(event)) = tokio::time::timeout(WAIT, observed.recv()).await {
            if let SessionEvent::CommandResult { command_id, ok, error, .. } = event
                && command_id == "tk"
            {
                assert!(!ok);
                assert!(
                    error.as_deref().is_some_and(|e| e.contains("takeover")),
                    "local CommandResult for tk must carry takeover reason: {error:?}"
                );
                saw_local_takeover = true;
                break;
            }
        }
        assert!(saw_local_takeover, "expected local SessionEvent::CommandResult for tk");

        // 4. Hand-back settles fresh snapshot + written IDR keyframe, then input succeeds again.
        bound.provider.end_takeover();
        assert!(!bound.provider.is_takeover_active());
        peer.act(vec![PeerAction::commands(4, vec![ready_update("hb", parse_dsl_line("click 480,300").unwrap())])])
            .await
            .unwrap();
        let res4 = peer.wait_until(WAIT, |o| o.command_result_messages.len() >= 4).await.unwrap();
        let r4 = parse_result(&res4.command_result_messages[3]);
        assert_eq!(r4["command_id"], "hb");
        assert_eq!(r4["status"], "succeeded");
        assert!(r4["code"].is_null());

        // 5. Raising the panic curtain blocks input everywhere and curtains the live preview.
        let pre_curtain = preview.latest().expect("pre-curtain ghost preview");
        tx.send(StdinLine::now("/curtain")).await.unwrap();
        let started = std::time::Instant::now();
        while !bound.provider.policy().load().curtain_active() && started.elapsed() < WAIT {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(bound.provider.policy().load().curtain_active());
        let is_curtain_frame = |f: &opendyv_platform::GhostFrame| {
            f.rgba.as_chunks::<4>().0.iter().all(|px| *px == [0, 0, 0, 255] || *px == [0xE6, 0xE6, 0xE6, 255])
        };
        let curtain_frame = loop {
            if let Some(next) = preview.latest()
                && !Arc::ptr_eq(&next, &pre_curtain)
                && is_curtain_frame(&next)
            {
                break next;
            }
            assert!(started.elapsed() < WAIT, "timed out waiting for curtained GhostPreview frame");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!((curtain_frame.width, curtain_frame.height), (640, 400));
        peer.act(vec![PeerAction::commands(5, vec![ready_update("curt", parse_dsl_line("click 480,300").unwrap())])])
            .await
            .unwrap();
        let res5 = peer.wait_until(WAIT, |o| o.command_result_messages.len() >= 5).await.unwrap();
        let r5 = parse_result(&res5.command_result_messages[4]);
        assert_eq!(r5["command_id"], "curt");
        assert_eq!(r5["status"], "failed");
        assert_eq!(r5["code"], "curtain_active");

        tx.send(StdinLine::now("/quit")).await.unwrap();
    };
    tokio::time::timeout(WAIT, async {
        tokio::select! {
            result = &mut run => panic!("early exit: {result:?}"),
            () = exercise => {}
        }
        (&mut run).await.unwrap();
    })
    .await
    .expect("live ghost privacy test timed out");
    peer.shutdown().await;
    server.shutdown().await;
}
