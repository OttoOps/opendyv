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
    assert!(!runtime.exists(), "ghost survived {exit}");
    peer.shutdown().await;
    server.shutdown().await;
}
