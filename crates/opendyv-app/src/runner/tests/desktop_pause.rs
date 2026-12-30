use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opendyv_platform::{
    DesktopAccess, DisplayInfo, EncodedVideoFrame, H264ScreenCapturer, PlatformError, PrivacyMaskProvider,
    PrivacyPolicyHandle, SessionDesktop, inspect_annex_b_frame,
};
use opendyv_protocol::{CommandBody, CommandKind, ServerEvent, parse_dsl_line};
use tokio::sync::{mpsc, oneshot, watch};

use super::*;

const SIZE: (u32, u32) = (160, 96);
const FPS: u32 = 10;

fn display() -> DisplayInfo {
    DisplayInfo {
        id: 1,
        name: "Win-1".into(),
        x: 0,
        y: 0,
        width: SIZE.0,
        height: SIZE.1,
        scale_factor: 1.0,
        is_primary: true,
    }
}

fn desktop_toggle() -> (Arc<AtomicBool>, SessionDesktop) {
    let switched = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&switched);
    let desktop = SessionDesktop::with_probe(move || {
        if flag.load(Ordering::Acquire) { DesktopAccess::SwitchedAway } else { DesktopAccess::Active }
    });
    (switched, desktop)
}

async fn wait_for_cached_paused(desktop: &SessionDesktop, expected: bool) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while desktop.cached_paused() != expected {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("desktop cached_paused did not reach {expected}"));
}

struct ScriptedCapturer {
    desktop: SessionDesktop,
    next_id: u8,
    fail_with: Arc<Mutex<Option<String>>>,
}

impl ScreenCapturer for ScriptedCapturer {
    fn frame(&mut self, _cancel: &AtomicBool) -> Result<EncodedVideoFrame, PlatformError> {
        if self.desktop.is_paused() {
            return Err(PlatformError::DesktopPaused);
        }
        if let Some(err) = self.fail_with.lock().unwrap().take() {
            return Err(PlatformError::Capture(err));
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        Ok(EncodedVideoFrame { is_keyframe: true, captured_at: Instant::now(), ..numbered_frame(id) })
    }

    fn desktop(&self) -> Option<SessionDesktop> {
        Some(self.desktop.clone())
    }

    fn stop(&mut self) {}
}

#[tokio::test]
async fn capture_handle_pauses_drops_held_frames_resumes_fresh_and_surfaces_unrelated_errors() {
    let (switched, desktop) = desktop_toggle();
    let fail_with: Arc<Mutex<Option<String>>> = Arc::default();
    let (frame_tx, mut frame_rx) = mpsc::channel(1);
    // Pre-fill channel so CaptureHandle holds the next keyframe in `held`.
    frame_tx.try_send(numbered_frame(250)).unwrap();

    let cap_desktop = desktop.clone();
    let cap_fail = Arc::clone(&fail_with);
    let (worker, ready) = CaptureHandle::spawn(Duration::from_millis(10), frame_tx, move |_| {
        Ok(ScriptedCapturer { desktop: cap_desktop, next_id: 1, fail_with: cap_fail })
    })
    .unwrap();
    ready.await.unwrap();
    worker.start();

    // Wait briefly so worker captures frame #1 and parks it in `held` (channel is full with #250).
    tokio::time::sleep(Duration::from_millis(40)).await;
    // Now switch desktop away (UAC): worker must drop `held` (#1) and stay alive without sending.
    switched.store(true, Ordering::Release);
    wait_for_cached_paused(&desktop, true).await;
    assert_eq!(frame_rx.recv().await.unwrap().annex_b.as_ref(), numbered_frame(250).annex_b.as_ref());
    assert!(
        tokio::time::timeout(Duration::from_millis(80), frame_rx.recv()).await.is_err(),
        "no frames may be sent while paused"
    );
    assert!(worker.finished.has_changed().is_ok(), "capture worker must remain alive while paused");

    // Resume desktop: worker must wake and emit a fresh frame (NOT the stale pre-pause #1!).
    switched.store(false, Ordering::Release);
    let _ = desktop.poll();
    let resumed = tokio::time::timeout(Duration::from_secs(2), frame_rx.recv()).await.unwrap().unwrap();
    assert_ne!(
        resumed.annex_b.as_ref(),
        numbered_frame(1).annex_b.as_ref(),
        "held pre-pause keyframe must not replay after resume"
    );

    // Unrelated capture error while active must still stop the worker and return an error.
    *fail_with.lock().unwrap() = Some("device lost".into());
    let err = tokio::time::timeout(Duration::from_secs(2), async { while frame_rx.recv().await.is_some() {} }).await;
    assert!(err.is_ok(), "worker should close frame channel on unrelated capture error");
    let join_err = worker.stop_and_join().await.unwrap_err();
    assert!(join_err.to_string().contains("screen capture stopped: screen capture error: device lost"), "{join_err}");
}

#[tokio::test]
async fn capture_startup_and_streaming_cancel_promptly_while_paused() {
    // 1. SessionCapture::start waits on DesktopPaused and cancels promptly.
    let (switched, desktop) = desktop_toggle();
    switched.store(true, Ordering::Release);
    let policy = PrivacyPolicyHandle::default();
    let provider = Arc::new(PrivacyMaskProvider::new(policy).with_desktop(desktop.clone()));
    let pixels = (SIZE.0 * SIZE.1 * 4) as usize;
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = Arc::clone(&cancel);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        cancel_bg.store(true, Ordering::Release);
    });
    let start_res = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::task::spawn_blocking(move || {
            let video =
                H264ScreenCapturer::from_rgba_source(display(), SIZE.0, FPS, move || Ok(vec![100u8; pixels])).unwrap();
            SessionCapture::start(video, display(), false, (Arc::default(), None), provider, None, &cancel).map(|_| ())
        }),
    )
    .await
    .expect("startup probe did not cancel promptly while desktop was paused")
    .unwrap();
    assert!(matches!(start_res, Err(PlatformError::Capture(ref msg)) if msg.contains("cancelled")));

    // 2. Active CaptureHandle paused on SwitchedAway stops and joins promptly.
    let (frame_tx, _frame_rx) = mpsc::channel(2);
    let cap_desktop = desktop.clone();
    let (worker, ready) = CaptureHandle::spawn(Duration::from_millis(20), frame_tx, move |_| {
        Ok(ScriptedCapturer { desktop: cap_desktop, next_id: 1, fail_with: Arc::default() })
    })
    .unwrap();
    ready.await.unwrap();
    worker.start();
    tokio::time::sleep(Duration::from_millis(40)).await;
    let stopped = tokio::time::timeout(Duration::from_secs(2), worker.stop_and_join()).await;
    assert!(stopped.is_ok(), "paused CaptureHandle hung on stop_and_join");
    stopped.unwrap().unwrap();
}

struct RecordingRunner {
    executed: Mutex<Vec<(String, CommandKind)>>,
    sleep_entered: Mutex<Option<oneshot::Sender<()>>>,
    sleep_release: Mutex<Option<oneshot::Receiver<()>>>,
    release_calls: AtomicUsize,
}

impl RecordingRunner {
    fn new() -> Self {
        Self {
            executed: Mutex::default(),
            sleep_entered: Mutex::default(),
            sleep_release: Mutex::default(),
            release_calls: AtomicUsize::new(0),
        }
    }
}

impl CommandRunner for RecordingRunner {
    async fn execute_cancellable(
        &self,
        command_id: &str,
        cmd: &CommandBody,
        _cancellation: Option<&watch::Receiver<bool>>,
    ) -> CommandExecutionResult {
        self.executed.lock().unwrap().push((command_id.to_owned(), cmd.kind.clone()));
        if cmd.kind == CommandKind::Sleep {
            if let Some(tx) = self.sleep_entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let rx = self.sleep_release.lock().unwrap().take();
            if let Some(rx) = rx {
                let _ = rx.await;
            }
        }
        CommandExecutionResult { command_id: command_id.to_owned(), ok: true, error: None, output: None, timing: None }
    }

    async fn cancel_owned_input(&self) {}

    async fn release_all(&self) -> Result<(), PlatformError> {
        self.release_calls.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

#[tokio::test]
async fn managed_session_survives_desktop_pause_rejects_input_without_replay_and_resumes_fresh_video() {
    let (switched, desktop) = desktop_toggle();
    let policy = PrivacyPolicyHandle::default();
    let provider = Arc::new(PrivacyMaskProvider::new(policy.clone()).with_desktop(desktop.clone()));
    let pixels = (SIZE.0 * SIZE.1 * 4) as usize;
    let phase = Arc::new(AtomicUsize::new(0));
    let phase_src = Arc::clone(&phase);
    let cap_provider = Arc::clone(&provider);

    let (frame_tx, mut frame_rx) = mpsc::channel(2);
    let (capture, ready) = CaptureHandle::spawn(Duration::from_millis(20), frame_tx, move |cancel| {
        let video = H264ScreenCapturer::from_rgba_source(display(), SIZE.0, FPS, move || {
            let shade = if phase_src.load(Ordering::Acquire) == 0 { 50u8 } else { 210u8 };
            Ok(vec![shade; pixels])
        })?;
        SessionCapture::start(video, display(), false, (Arc::default(), None), cap_provider, None, cancel)
    })
    .unwrap();
    ready.await.unwrap();
    capture.start();

    let (ev_tx, ev_rx) = mpsc::channel(16);
    let (mut session, _closed_tx) = FakeSession::new(ev_rx);
    let sent_results = Arc::clone(&session.sent_results);
    let sent_video_frames = Arc::clone(&session.sent_video_frames);
    let mut results_rx = session.results_count_tx.subscribe();
    let mut video_count_rx = session.sent_video.subscribe();

    let (_stdin_tx, mut stdin_rx) = mpsc::channel(4);
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let runner = Arc::new(RecordingRunner::new());
    let (sleep_entered_tx, sleep_entered_rx) = oneshot::channel();
    let (sleep_release_tx, sleep_release_rx) = oneshot::channel();
    *runner.sleep_entered.lock().unwrap() = Some(sleep_entered_tx);
    *runner.sleep_release.lock().unwrap() = Some(sleep_release_rx);

    let logs = Arc::new(Mutex::new(Vec::<String>::new()));
    let log_sink = Arc::clone(&logs);
    let (connected_tx, connected_rx) = oneshot::channel();
    let connected_once = Mutex::new(Some(connected_tx));
    let observe: Observer = Arc::new(move |ev| match ev {
        SessionEvent::Connected => {
            if let Some(tx) = connected_once.lock().unwrap().take() {
                let _ = tx.send(());
            }
        }
        SessionEvent::Log(line) => log_sink.lock().unwrap().push(line),
        _ => {}
    });

    let config = EventLoopConfig {
        privacy: Some(policy.clone()),
        desktop: desktop.clone(),
        observe: Some(observe),
        quiet_stdout: true,
        ..Default::default()
    };
    let overlay = Arc::new(OverlayState::new());
    let runner_task = Arc::clone(&runner);
    let overlay_task = Arc::clone(&overlay);
    let driver = tokio::spawn(async move {
        run_managed_session(
            &mut session,
            runner_task.as_ref(),
            overlay_task.as_ref(),
            None,
            Some(capture),
            None,
            &mut frame_rx,
            &mut stdin_rx,
            config,
            async {
                let _ = shutdown_rx.await;
            },
        )
        .await
    });

    // Phase 1: session connects and streams initial frames while Active.
    tokio::time::timeout(Duration::from_secs(5), connected_rx).await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(2), video_count_rx.wait_for(|ids| ids.len() >= 2)).await.unwrap().unwrap();

    // Start a batch with Sleep so a second pre-pause batch queues behind it while UAC arrives.
    ev_tx
        .send(ServerEvent::ComputerCommands {
            batch_seq: Some(1),
            updates: vec![
                ready_update("sleep-1", parse_dsl_line("sleep 100").unwrap()),
                ready_update("move-after-sleep", parse_dsl_line("move 10,20").unwrap()),
            ],
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), sleep_entered_rx).await.unwrap().unwrap();

    // Queue another batch BEFORE UAC while Sleep is running (must NOT replay after UAC!).
    ev_tx
        .send(ServerEvent::ComputerCommands {
            batch_seq: Some(2),
            updates: vec![ready_update("queued-pre-uac", parse_dsl_line("click 30,40").unwrap())],
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Phase 2: UAC desktop switch occurs while Sleep is running.
    switched.store(true, Ordering::Release);
    let _ = desktop.poll();
    // Queue another batch DURING UAC pause (must be rejected, never replayed).
    ev_tx
        .send(ServerEvent::ComputerCommands {
            batch_seq: Some(3),
            updates: vec![ready_update("during-uac", parse_dsl_line("type secret").unwrap())],
        })
        .await
        .unwrap();
    // Let Sleep finish while UAC is active.
    let _ = sleep_release_tx.send(());

    // All three batches finish reporting while session stays connected.
    tokio::time::timeout(Duration::from_secs(2), results_rx.wait_for(|&n| n >= 3)).await.unwrap().unwrap();
    let count_while_paused = video_count_rx.borrow().len();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        video_count_rx.borrow().len(),
        count_while_paused,
        "zero video frames may be sent while desktop is paused"
    );

    // Verify none of the post-switch or queued input commands executed, and all reported DesktopPaused.
    {
        let executed = runner.executed.lock().unwrap();
        assert_eq!(
            &*executed,
            &[("sleep-1".to_owned(), CommandKind::Sleep)],
            "no remote input command may execute or replay during/after desktop pause"
        );
        let results = sent_results.lock().unwrap();
        let find =
            |id: &str| results.iter().flat_map(|(_, list)| list.iter()).find(|r| r.command_id == id).cloned().unwrap();
        for id in ["move-after-sleep", "queued-pre-uac", "during-uac"] {
            let res = find(id);
            assert!(!res.ok, "{id} must fail");
            assert!(
                res.error.as_deref().unwrap_or_default().contains("session desktop paused"),
                "{id}: {:?}",
                res.error
            );
        }
    }
    assert!(!policy.load().curtain_active(), "UAC pause must not flip manual /curtain");

    // Phase 3: Original desktop returns -> fresh IDR video resumes and new commands succeed.
    phase.store(1, Ordering::Release);
    let resumed_at = Instant::now();
    switched.store(false, Ordering::Release);
    let _ = desktop.poll();

    tokio::time::timeout(Duration::from_secs(2), video_count_rx.wait_for(|ids| ids.len() > count_while_paused))
        .await
        .unwrap()
        .unwrap();
    {
        let frames = sent_video_frames.lock().unwrap();
        let resumed_frame = &frames[count_while_paused];
        assert!(
            resumed_frame.captured_at >= resumed_at,
            "first post-resume video frame must be captured after desktop return"
        );
        assert!(resumed_frame.is_keyframe, "first post-resume frame must be marked as a keyframe");
        assert!(
            inspect_annex_b_frame(&resumed_frame.annex_b).has_idr,
            "first video frame after desktop resume must contain an IDR slice"
        );
    }

    ev_tx
        .send(ServerEvent::ComputerCommands {
            batch_seq: Some(4),
            updates: vec![ready_update("post-resume-click", parse_dsl_line("click 50,60").unwrap())],
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), results_rx.wait_for(|&n| n >= 4)).await.unwrap().unwrap();
    {
        let results = sent_results.lock().unwrap();
        let post =
            results.iter().flat_map(|(_, list)| list.iter()).find(|r| r.command_id == "post-resume-click").unwrap();
        assert!(post.ok, "new post-resume command must succeed: {:?}", post.error);
    }

    let _ = shutdown_tx.send(());
    tokio::time::timeout(Duration::from_secs(3), driver).await.unwrap().unwrap().unwrap();
    let log_lines = logs.lock().unwrap();
    assert!(log_lines.iter().any(|l| l.contains("Session desktop paused")), "{log_lines:?}");
    assert!(log_lines.iter().any(|l| l.contains("Session desktop returned")), "{log_lines:?}");
}

#[tokio::test]
async fn managed_session_is_stoppable_during_desktop_pause_via_quit_shutdown_and_remote_stop() {
    #[derive(Clone, Copy)]
    enum StopWay {
        Quit,
        Shutdown,
        RemoteStop,
    }

    for way in [StopWay::Quit, StopWay::Shutdown, StopWay::RemoteStop] {
        let (switched, desktop) = desktop_toggle();
        let (frame_tx, mut frame_rx) = mpsc::channel(2);
        let cap_desktop = desktop.clone();
        let (capture, ready) = CaptureHandle::spawn(Duration::from_millis(15), frame_tx, move |_| {
            Ok(ScriptedCapturer { desktop: cap_desktop, next_id: 1, fail_with: Arc::default() })
        })
        .unwrap();
        ready.await.unwrap();
        capture.start();

        let (ev_tx, ev_rx) = mpsc::channel(8);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let sent_results = Arc::clone(&session.sent_results);
        let (stdin_tx, mut stdin_rx) = mpsc::channel(4);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let runner = RecordingRunner::new();
        let overlay = OverlayState::new();
        let (connected_tx, connected_rx) = oneshot::channel();
        let connected_once = Mutex::new(Some(connected_tx));
        let observe: Observer = Arc::new(move |ev| {
            if matches!(ev, SessionEvent::Connected)
                && let Some(tx) = connected_once.lock().unwrap().take()
            {
                let _ = tx.send(());
            }
        });
        let config = EventLoopConfig {
            desktop: desktop.clone(),
            observe: Some(observe),
            quiet_stdout: true,
            ..Default::default()
        };
        let driver = tokio::spawn(async move {
            run_managed_session(
                &mut session,
                &runner,
                &overlay,
                None,
                Some(capture),
                None,
                &mut frame_rx,
                &mut stdin_rx,
                config,
                async {
                    let _ = shutdown_rx.await;
                },
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(2), connected_rx).await.unwrap().unwrap();
        switched.store(true, Ordering::Release);
        let _ = desktop.poll();
        tokio::time::sleep(Duration::from_millis(40)).await;

        match way {
            StopWay::Quit => stdin_tx.send(StdinLine::now("/quit")).await.unwrap(),
            StopWay::Shutdown => {
                let _ = shutdown_tx.send(());
            }
            StopWay::RemoteStop => {
                ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(1),
                        updates: vec![ready_update("stop-1", CommandBody::empty(CommandKind::Stop))],
                    })
                    .await
                    .unwrap();
            }
        }
        let outcome = tokio::time::timeout(Duration::from_secs(3), driver).await.unwrap().unwrap();
        assert!(outcome.is_ok(), "session failed to stop cleanly while paused: {outcome:?}");
        if matches!(way, StopWay::RemoteStop) {
            let results = sent_results.lock().unwrap();
            assert!(results.iter().flat_map(|(_, r)| r).any(|r| r.command_id == "stop-1" && r.ok));
        }
    }
}

#[tokio::test]
async fn managed_session_still_fails_on_unrelated_capture_error() {
    let (_switched, desktop) = desktop_toggle();
    let fail_with: Arc<Mutex<Option<String>>> = Arc::default();
    let cap_fail = Arc::clone(&fail_with);
    let cap_desktop = desktop.clone();
    let (frame_tx, mut frame_rx) = mpsc::channel(2);
    let (capture, ready) = CaptureHandle::spawn(Duration::from_millis(15), frame_tx, move |_| {
        Ok(ScriptedCapturer { desktop: cap_desktop, next_id: 1, fail_with: cap_fail })
    })
    .unwrap();
    ready.await.unwrap();
    capture.start();

    let (_ev_tx, ev_rx) = mpsc::channel(4);
    let (mut session, _closed_tx) = FakeSession::new(ev_rx);
    let (_stdin_tx, mut stdin_rx) = mpsc::channel(4);
    let runner = RecordingRunner::new();
    let overlay = OverlayState::new();
    let (connected_tx, connected_rx) = oneshot::channel();
    let connected_once = Mutex::new(Some(connected_tx));
    let observe: Observer = Arc::new(move |ev| {
        if matches!(ev, SessionEvent::Connected)
            && let Some(tx) = connected_once.lock().unwrap().take()
        {
            let _ = tx.send(());
        }
    });
    let config = EventLoopConfig { desktop, observe: Some(observe), quiet_stdout: true, ..Default::default() };
    let driver = tokio::spawn(async move {
        run_managed_session(
            &mut session,
            &runner,
            &overlay,
            None,
            Some(capture),
            None,
            &mut frame_rx,
            &mut stdin_rx,
            config,
            std::future::pending(),
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(2), connected_rx).await.unwrap().unwrap();
    *fail_with.lock().unwrap() = Some("GDI fatal error".into());
    let err = tokio::time::timeout(Duration::from_secs(3), driver).await.unwrap().unwrap().unwrap_err();
    assert!(err.to_string().contains("screen capture stopped: screen capture error: GDI fatal error"), "{err}");
}

#[tokio::test]
async fn session_video_drops_queued_and_pre_resume_frames_during_desktop_pause() {
    let (switched, desktop) = desktop_toggle();
    let (frame_tx, mut frame_rx) = mpsc::channel(4);
    let (_ev_tx, ev_rx) = mpsc::channel(1);
    let (session, _closed) = FakeSession::new(ev_rx);
    let shown = |_picture: PictureSize| {};
    let mut video = SessionVideo::new(&mut frame_rx, &shown).with_desktop(&desktop);

    // Frame queued before pause, then desktop switches away and returns before video drains it.
    let pre_pause = EncodedVideoFrame { captured_at: Instant::now(), ..numbered_frame(1) };
    frame_tx.try_send(pre_pause).unwrap();
    switched.store(true, Ordering::Release);
    let _ = desktop.poll();
    let during_pause = EncodedVideoFrame { captured_at: Instant::now(), ..numbered_frame(2) };
    frame_tx.try_send(during_pause).unwrap();
    std::thread::sleep(Duration::from_millis(5));
    switched.store(false, Ordering::Release);
    let _ = desktop.poll();
    let post_resume = EncodedVideoFrame { captured_at: Instant::now(), ..numbered_frame(3) };
    frame_tx.try_send(post_resume).unwrap();

    // Only frame #3 (captured after resume) is admitted; #1 and #2 are dropped.
    let VideoActivity::Frame(admitted) = video.next_activity().await else {
        panic!("expected post-resume video frame");
    };
    assert_eq!(admitted.annex_b.as_ref(), numbered_frame(3).annex_b.as_ref());

    // A frame staged in `sending` before transport write starts is also dropped if desktop pauses.
    video.start_write(&session, admitted);
    switched.store(true, Ordering::Release);
    let _ = desktop.poll();
    drop(frame_tx);
    let next = video.next_activity().await;
    assert!(matches!(next, VideoActivity::Closed), "staged write must be dropped when paused");
    assert_eq!(*session.finished_video.borrow(), 0, "dropped staged frame must never reach transport");
}

#[tokio::test]
async fn session_video_cancels_started_pending_write_on_desktop_pause_and_repoll() {
    // Case 1: Write has already started and is awaiting the transport when desktop pauses ->
    // `next_activity` cancels it immediately via the desktop transition watch.
    {
        let (switched, desktop) = desktop_toggle();
        let policy = PrivacyPolicyHandle::default();
        let (frame_tx, mut frame_rx) = mpsc::channel(4);
        let (_ev_tx, ev_rx) = mpsc::channel(1);
        let (session, _closed) = FakeSession::new(ev_rx);
        let (entered, release) = session.stall_video();
        let shown = |_picture: PictureSize| {};
        let pause_cb = |_: Option<Unavailable>| {};
        let mut video =
            SessionVideo::new(&mut frame_rx, &shown).with_desktop(&desktop).with_privacy(policy.health(), &pause_cb);

        let frame = EncodedVideoFrame { protect_epoch: 5, captured_at: Instant::now(), ..numbered_frame(10) };
        video.start_write(&session, frame);

        let switched_bg = Arc::clone(&switched);
        let desktop_bg = desktop.clone();
        let dropper = tokio::spawn(async move {
            entered.await.unwrap();
            switched_bg.store(true, Ordering::Release);
            let _ = desktop_bg.poll();
            // Close the frame channel after pausing so next_activity returns Closed once it drops
            // the cancelled in-flight write.
            drop(frame_tx);
            // Release the stalled transport gate only after the desktop switch; cancelled write
            // must already be dropped and never finish.
            tokio::time::sleep(Duration::from_millis(25)).await;
            let _ = release.send(());
        });

        let activity = tokio::time::timeout(Duration::from_secs(2), video.next_activity())
            .await
            .expect("started pending write did not cancel promptly on desktop pause");
        dropper.await.unwrap();
        assert!(matches!(activity, VideoActivity::Closed), "in-flight write must be cancelled on pause");
        assert_eq!(*session.finished_video.borrow(), 0, "cancelled write must never finish");
        assert_eq!(policy.health().keyframe_epoch(), 0, "cancelled write must not record keyframe_epoch");
    }

    // Case 2: Write has already started, outer select cancels `next_activity`, desktop switches
    // away and returns, then `next_activity` is polled again -> started pre-pause write is dropped
    // without resuming or reaching the transport.
    {
        let (switched, desktop) = desktop_toggle();
        let (frame_tx, mut frame_rx) = mpsc::channel(4);
        let (_ev_tx, ev_rx) = mpsc::channel(1);
        let (session, _closed) = FakeSession::new(ev_rx);
        let (entered, release) = session.stall_video();
        let shown = |_picture: PictureSize| {};
        let mut video = SessionVideo::new(&mut frame_rx, &shown).with_desktop(&desktop);

        let pre_pause = EncodedVideoFrame { captured_at: Instant::now(), ..numbered_frame(11) };
        video.start_write(&session, pre_pause);

        // Poll `next_activity` just long enough to start the transport write (`started = true`),
        // then cancel the `next_activity` future like an outer `tokio::select!` branch would.
        tokio::select! {
            biased;
            _ = entered => {}
            _ = video.next_activity() => panic!("stalled write should not complete before release"),
        }

        // Desktop pauses and resumes before `next_activity` is polled again; release the gate so
        // the stale write would immediately complete if it were ever polled again.
        switched.store(true, Ordering::Release);
        let _ = desktop.poll();
        std::thread::sleep(Duration::from_millis(5));
        switched.store(false, Ordering::Release);
        let _ = desktop.poll();
        let _ = release.send(());

        let fresh = EncodedVideoFrame { captured_at: Instant::now(), ..numbered_frame(12) };
        frame_tx.try_send(fresh).unwrap();
        let VideoActivity::Frame(admitted) = tokio::time::timeout(Duration::from_secs(2), video.next_activity())
            .await
            .expect("re-polled next_activity hung")
        else {
            panic!("stale started write must be dropped in favor of fresh post-resume frame");
        };
        assert_eq!(admitted.annex_b.as_ref(), numbered_frame(12).annex_b.as_ref());
        assert_eq!(*session.finished_video.borrow(), 0, "stale started write must never complete on repoll");
    }
}

#[tokio::test]
async fn resume_barrier_stays_fresh_and_clears_after_idle_delay_without_window_rules() {
    use opendyv_platform::{
        DesktopCommandExecutor, ExecutorConfig, InputPrivacy, WindowId, WindowInfo, WindowQuery, WindowRect,
        WindowSnapshotPublisher, WindowTracker, WindowTrackingCapability,
    };

    struct StaticTracker(DisplayInfo);
    impl WindowTracker for StaticTracker {
        fn capability(&self) -> WindowTrackingCapability {
            WindowTrackingCapability::Full
        }
        fn query(&self) -> std::result::Result<WindowQuery, String> {
            Ok(WindowQuery {
                taken_at: Instant::now(),
                capability: WindowTrackingCapability::Full,
                windows: vec![WindowInfo {
                    id: WindowId(1),
                    app_id: Some("org.example.Editor".into()),
                    bounds: WindowRect::from(&self.0),
                    is_visible: true,
                    is_focused: true,
                    ..WindowInfo::default()
                }],
                shown_workspaces: Vec::new(),
                focus_known: true,
                popups_known: true,
            })
        }
    }

    let (switched, desktop) = desktop_toggle();
    let disp = display();
    // Policy with NO window rules and NO lens (just default privacy + active window tracker).
    let policy = PrivacyPolicyHandle::default();
    let windows = WindowSnapshotPublisher::new();
    let provider = Arc::new(
        PrivacyMaskProvider::new(policy)
            .with_desktop(desktop.clone())
            .with_windows(windows.clone())
            .with_video_enabled(false),
    );
    let (tx, rx) = std::sync::mpsc::channel();
    let control = Arc::new(crate::preferences::WindowRefreshControl::new(tx));
    // 4 fps -> max_snapshot_age = 500ms, refresh period = 125ms.
    let refresh = WindowRefresh::spawn(
        Box::new(StaticTracker(disp.clone())),
        Arc::clone(&provider),
        disp.clone(),
        4,
        false,
        control,
        rx,
    )
    .unwrap();
    let privacy = InputPrivacy {
        provider: Arc::clone(&provider),
        max_snapshot_age: Duration::from_millis(500),
        settle: Duration::from_millis(20),
    };
    let exec = DesktopCommandExecutor::new(
        ExecutorConfig { dry_run: true, display: disp, ghost: None, force_backend: None, privacy: Some(privacy) },
        Arc::default(),
    )
    .unwrap();

    // Pause then resume desktop, then wait LONGER than max_snapshot_age (650ms > 500ms) before
    // sending the first post-resume command.
    switched.store(true, Ordering::Release);
    let _ = desktop.poll();
    switched.store(false, Ordering::Release);
    let _ = desktop.poll();
    assert!(provider.needs_windows(Instant::now()), "tracker must stay active while desktop_resume is pending");

    tokio::time::sleep(Duration::from_millis(650)).await;
    assert!(
        provider.needs_windows(Instant::now()),
        "tracker must remain active past snapshot expiry until the input gate clears desktop_resume"
    );

    let res = exec.execute("after-idle", &parse_dsl_line("click 20,20").unwrap()).await;
    assert!(res.ok, "delayed post-resume command must succeed instead of wedging: {:?}", res.error);
    assert!(
        !provider.needs_windows(Instant::now()),
        "window tracker should return to idle once the input gate clears desktop_resume"
    );

    drop(refresh);
}

#[tokio::test]
async fn pending_local_confirmation_rejects_pre_uac_command_after_desktop_switch_without_replay() {
    use opendyv_platform::{
        DesktopCommandExecutor, ExecutorConfig, InputGateConfig, InputPrivacy, PrivacyPolicy, PrivacyProfile, WindowId,
        WindowInfo, WindowQuery, WindowRect, WindowSnapshotPublisher, WindowTrackingCapability,
    };

    let (switched, desktop) = desktop_toggle();
    let disp = display();
    let policy = PrivacyPolicyHandle::new(
        PrivacyProfile::Default,
        PrivacyPolicy {
            input_gates: InputGateConfig { confirm_on_terminal_type: true, ..InputGateConfig::default() },
            ..PrivacyPolicy::default()
        },
    )
    .unwrap();
    let windows = WindowSnapshotPublisher::new();
    let publish_terminal = |pub_: &WindowSnapshotPublisher| {
        pub_.publish_query(WindowQuery {
            taken_at: Instant::now(),
            capability: WindowTrackingCapability::Full,
            windows: vec![WindowInfo {
                id: WindowId(7),
                app_id: Some("org.gnome.Terminal".into()),
                bounds: WindowRect::from(&disp),
                is_visible: true,
                is_focused: true,
                ..WindowInfo::default()
            }],
            shown_workspaces: Vec::new(),
            focus_known: true,
            popups_known: true,
        });
    };
    publish_terminal(&windows);
    let provider = Arc::new(
        PrivacyMaskProvider::new(policy.clone())
            .with_desktop(desktop.clone())
            .with_windows(windows.clone())
            .with_video_enabled(false),
    );
    let privacy = InputPrivacy {
        provider: Arc::clone(&provider),
        max_snapshot_age: Duration::from_secs(10),
        settle: Duration::ZERO,
    };
    let executor = DesktopCommandExecutor::new(
        ExecutorConfig {
            dry_run: true,
            display: disp.clone(),
            ghost: None,
            force_backend: None,
            privacy: Some(privacy),
        },
        Arc::default(),
    )
    .unwrap();

    let (asked_tx, asked_rx) = oneshot::channel::<()>();
    let asked_once = Arc::new(Mutex::new(Some(asked_tx)));
    let (approve_tx, approve_rx) = oneshot::channel::<ConfirmResponse>();
    let approve_slot = Arc::new(Mutex::new(Some(approve_rx)));
    let windows_after_approve = windows.clone();
    let disp_after_approve = disp.clone();
    let confirm: ConfirmHandler = Arc::new(move |_req| {
        if let Some(tx) = asked_once.lock().unwrap().take() {
            let _ = tx.send(());
        }
        let rx = approve_slot.lock().unwrap().take();
        let win = windows_after_approve.clone();
        let d = disp_after_approve.clone();
        Box::pin(async move {
            match rx {
                Some(rx) => rx.await.unwrap_or(ConfirmResponse::Approved),
                None => {
                    // Mirror live `WindowRefresh` publishing a post-approval window snapshot.
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(15)).await;
                        win.publish_query(WindowQuery {
                            taken_at: Instant::now(),
                            capability: WindowTrackingCapability::Full,
                            windows: vec![WindowInfo {
                                id: WindowId(7),
                                app_id: Some("org.gnome.Terminal".into()),
                                bounds: WindowRect::from(&d),
                                is_visible: true,
                                is_focused: true,
                                ..WindowInfo::default()
                            }],
                            shown_workspaces: Vec::new(),
                            focus_known: true,
                            popups_known: true,
                        });
                    });
                    ConfirmResponse::Approved
                }
            }
        })
    });

    let (ev_tx, ev_rx) = mpsc::channel(8);
    let (mut session, _closed) = FakeSession::new(ev_rx);
    let sent_results = Arc::clone(&session.sent_results);
    let mut results_rx = session.results_count_tx.subscribe();
    let (_frame_tx, mut frame_rx) = mpsc::channel(1);
    let (_stdin_tx, mut stdin_rx) = mpsc::channel(4);
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let overlay = OverlayState::new();
    let config = EventLoopConfig {
        privacy: Some(policy),
        desktop: desktop.clone(),
        confirm: Some(confirm),
        quiet_stdout: true,
        ..Default::default()
    };

    let driver = tokio::spawn(async move {
        run_managed_session(
            &mut session,
            &executor,
            &overlay,
            None,
            None,
            None,
            &mut frame_rx,
            &mut stdin_rx,
            config,
            async {
                let _ = shutdown_rx.await;
            },
        )
        .await
    });

    // Send terminal typing command -> blocks waiting for local confirmation.
    ev_tx
        .send(ServerEvent::ComputerCommands {
            batch_seq: Some(1),
            updates: vec![ready_update(
                "term-type-1",
                CommandBody { text: Some("rm -rf /tmp/x".into()), ..CommandBody::empty(CommandKind::Text) },
            )],
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), asked_rx).await.unwrap().unwrap();

    // UAC switches away and returns while confirmation is pending, then user approves late.
    switched.store(true, Ordering::Release);
    wait_for_cached_paused(&desktop, true).await;
    switched.store(false, Ordering::Release);
    wait_for_cached_paused(&desktop, false).await;
    publish_terminal(&windows);
    let _ = approve_tx.send(ConfirmResponse::Approved);

    tokio::time::timeout(Duration::from_secs(2), results_rx.wait_for(|&n| n >= 1)).await.unwrap().unwrap();
    {
        let results = sent_results.lock().unwrap();
        let res = results.iter().flat_map(|(_, r)| r).find(|r| r.command_id == "term-type-1").unwrap();
        assert!(!res.ok, "pre-UAC command pending confirmation must not replay after resume");
        assert!(res.error.as_deref().unwrap_or_default().contains("session desktop paused"), "{:?}", res.error);
    }

    // A fresh post-resume command succeeds after approving.
    publish_terminal(&windows);
    ev_tx
        .send(ServerEvent::ComputerCommands {
            batch_seq: Some(2),
            updates: vec![ready_update(
                "term-type-2",
                CommandBody { text: Some("echo ok".into()), ..CommandBody::empty(CommandKind::Text) },
            )],
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), results_rx.wait_for(|&n| n >= 2)).await.unwrap().unwrap();
    {
        let results = sent_results.lock().unwrap();
        let res = results.iter().flat_map(|(_, r)| r).find(|r| r.command_id == "term-type-2").unwrap();
        assert!(res.ok, "fresh post-resume command must succeed: {:?}", res.error);
    }

    let _ = shutdown_tx.send(());
    tokio::time::timeout(Duration::from_secs(3), driver).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn no_video_session_detects_complete_desktop_switch_during_sleep_and_stops_cleanly_while_paused() {
    let (switched, desktop) = desktop_toggle();
    let held_shift = Arc::new(AtomicBool::new(false));
    let resume_hook_fired = Arc::new(AtomicUsize::new(0));
    let hook_counter = Arc::clone(&resume_hook_fired);
    let hook_held = Arc::clone(&held_shift);
    let resume_hook: Arc<opendyv_platform::DesktopHook> = Arc::new(move |access| {
        if access == DesktopAccess::Active {
            hook_held.store(false, Ordering::Release);
            hook_counter.fetch_add(1, Ordering::AcqRel);
        }
    });
    desktop.on_transition(&resume_hook);

    let (ev_tx, ev_rx) = mpsc::channel(8);
    let (mut session, _closed) = FakeSession::new(ev_rx);
    let sent_results = Arc::clone(&session.sent_results);
    let mut results_rx = session.results_count_tx.subscribe();
    let (_frame_tx, mut frame_rx) = mpsc::channel(1);
    let (_stdin_tx, mut stdin_rx) = mpsc::channel(4);
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    let runner = Arc::new(RecordingRunner::new());
    let (sleep_entered_tx, sleep_entered_rx) = oneshot::channel();
    let (sleep_release_tx, sleep_release_rx) = oneshot::channel();
    *runner.sleep_entered.lock().unwrap() = Some(sleep_entered_tx);
    *runner.sleep_release.lock().unwrap() = Some(sleep_release_rx);

    let overlay = OverlayState::new();
    let config = EventLoopConfig { desktop: desktop.clone(), quiet_stdout: true, ..Default::default() };
    let runner_task = Arc::clone(&runner);
    let driver = tokio::spawn(async move {
        // `capture: None` mirrors `--no-video`.
        run_managed_session(
            &mut session,
            runner_task.as_ref(),
            &overlay,
            None,
            None,
            None,
            &mut frame_rx,
            &mut stdin_rx,
            config,
            async {
                let _ = shutdown_rx.await;
            },
        )
        .await
    });

    // 1. Idle `--no-video` session with a held modifier: complete UAC cycle with no command
    //    traffic must still be observed by `DesktopPoller` so the resume hook releases the hold.
    ev_tx
        .send(ServerEvent::ComputerCommands {
            batch_seq: Some(1),
            updates: vec![ready_update("hold-no-video", parse_dsl_line("hold shift").unwrap())],
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), results_rx.wait_for(|&n| n >= 1)).await.unwrap().unwrap();
    held_shift.store(true, Ordering::Release);
    switched.store(true, Ordering::Release);
    wait_for_cached_paused(&desktop, true).await;
    switched.store(false, Ordering::Release);
    tokio::time::timeout(Duration::from_secs(2), async {
        while held_shift.load(Ordering::Acquire) || resume_hook_fired.load(Ordering::Acquire) < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("idle --no-video DesktopPoller missed complete switch and did not release held shift");

    // 2. Sleeping batch in `--no-video`: complete UAC cycle during Sleep must reject queued work.
    ev_tx
        .send(ServerEvent::ComputerCommands {
            batch_seq: Some(2),
            updates: vec![
                ready_update("sleep-no-video", parse_dsl_line("sleep 1000").unwrap()),
                ready_update(
                    "type-after-sleep",
                    CommandBody { text: Some("secret".into()), ..CommandBody::empty(CommandKind::Text) },
                ),
            ],
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), sleep_entered_rx).await.unwrap().unwrap();

    switched.store(true, Ordering::Release);
    wait_for_cached_paused(&desktop, true).await;
    switched.store(false, Ordering::Release);
    tokio::time::timeout(Duration::from_secs(2), async {
        while resume_hook_fired.load(Ordering::Acquire) < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("--no-video DesktopPoller missed complete SwitchedAway -> Active cycle during sleep");

    let _ = sleep_release_tx.send(());
    tokio::time::timeout(Duration::from_secs(2), results_rx.wait_for(|&n| n >= 2)).await.unwrap().unwrap();
    {
        let executed = runner.executed.lock().unwrap();
        assert_eq!(
            &*executed,
            &[("hold-no-video".to_owned(), CommandKind::Hold), ("sleep-no-video".to_owned(), CommandKind::Sleep)]
        );
        let results = sent_results.lock().unwrap();
        let res = results.iter().flat_map(|(_, r)| r).find(|r| r.command_id == "type-after-sleep").unwrap();
        assert!(!res.ok, "queued command after complete UAC cycle in --no-video must not execute");
        assert!(res.error.as_deref().unwrap_or_default().contains("session desktop paused"), "{:?}", res.error);
    }

    // 3. Shutdown while switched away in `--no-video` exits promptly without waiting for return.
    switched.store(true, Ordering::Release);
    wait_for_cached_paused(&desktop, true).await;
    let _ = shutdown_tx.send(());
    tokio::time::timeout(Duration::from_secs(2), driver).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn desktop_poller_spawn_failure_aborts_startup_with_cleanup_and_keeps_no_poll_working() {
    // 1. When a desktop monitor is required (`needs_polling() == true`), thread spawn failure must
    //    abort startup with context and run teardown cleanup before accepting any command.
    for with_capture in [false, true] {
        let (_switched, desktop) = desktop_toggle();
        assert!(desktop.needs_polling());
        let (frame_tx, mut frame_rx) = mpsc::channel(2);
        let capture = if with_capture {
            let cap_desktop = desktop.clone();
            let (worker, ready) = CaptureHandle::spawn(Duration::from_millis(20), frame_tx, move |_| {
                Ok(ScriptedCapturer { desktop: cap_desktop, next_id: 1, fail_with: Arc::default() })
            })
            .unwrap();
            ready.await.unwrap();
            worker.start();
            Some(worker)
        } else {
            drop(frame_tx);
            None
        };

        let (ev_tx, ev_rx) = mpsc::channel(4);
        // Pre-queue a command that must NEVER execute if monitor startup fails.
        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![ready_update("must-not-run", parse_dsl_line("click 10,20").unwrap())],
            })
            .await
            .unwrap();
        let (mut session, _closed) = FakeSession::new(ev_rx);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(2);
        let runner = RecordingRunner::new();
        let overlay = OverlayState::new();
        let ended = Arc::new(Mutex::new(Vec::<bool>::new()));
        let ended_sink = Arc::clone(&ended);
        let observe: Observer = Arc::new(move |ev| {
            if let SessionEvent::Ended { ok } = ev {
                ended_sink.lock().unwrap().push(ok);
            }
        });
        let config = EventLoopConfig {
            desktop,
            observe: Some(observe),
            quiet_stdout: true,
            desktop_poller_spawn_error: Some("synthetic thread limit"),
            ..Default::default()
        };

        let err = tokio::time::timeout(
            Duration::from_secs(2),
            run_managed_session(
                &mut session,
                &runner,
                &overlay,
                None,
                capture,
                None,
                &mut frame_rx,
                &mut stdin_rx,
                config,
                std::future::pending(),
            ),
        )
        .await
        .expect("startup failure hung")
        .unwrap_err();
        let chain = format!("{err:#}");
        assert!(chain.contains("failed to spawn the session desktop monitor thread"), "{chain}");
        assert!(chain.contains("synthetic thread limit"), "{chain}");
        assert!(runner.executed.lock().unwrap().is_empty(), "no command may run after desktop poller spawn failure");
        assert!(runner.release_calls.load(Ordering::Acquire) >= 1, "executor shutdown must run during cleanup");
        assert_eq!(session.close_calls.load(Ordering::SeqCst), 1, "session transport must close during cleanup");
        assert_eq!(*ended.lock().unwrap(), [false], "SessionEvent::Ended(false) must be emitted");
    }

    // 2. When no polling is needed (`needs_polling() == false`), `DesktopPoller` returns Ok(None)
    //    without spawning a thread and the session accepts commands normally.
    {
        let desktop = SessionDesktop::never_paused();
        assert!(!desktop.needs_polling());
        assert!(
            DesktopPoller::spawn_with(desktop.clone(), |_| Err(std::io::Error::other("must not spawn")))
                .unwrap()
                .is_none()
        );
        let (ev_tx, ev_rx) = mpsc::channel(4);
        let (mut session, _closed) = FakeSession::new(ev_rx);
        let sent_results = Arc::clone(&session.sent_results);
        let mut results_rx = session.results_count_tx.subscribe();
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(2);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let runner = RecordingRunner::new();
        let overlay = OverlayState::new();
        let config = EventLoopConfig {
            desktop,
            quiet_stdout: true,
            desktop_poller_spawn_error: Some("must not spawn"),
            ..Default::default()
        };
        let driver = tokio::spawn(async move {
            run_managed_session(
                &mut session,
                &runner,
                &overlay,
                None,
                None,
                None,
                &mut frame_rx,
                &mut stdin_rx,
                config,
                async {
                    let _ = shutdown_rx.await;
                },
            )
            .await
        });

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![ready_update("ok-no-poll", parse_dsl_line("click 10,20").unwrap())],
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), results_rx.wait_for(|&n| n >= 1)).await.unwrap().unwrap();
        {
            let results = sent_results.lock().unwrap();
            assert!(results.iter().flat_map(|(_, r)| r).any(|r| r.command_id == "ok-no-poll" && r.ok));
        }
        let _ = shutdown_tx.send(());
        tokio::time::timeout(Duration::from_secs(2), driver).await.unwrap().unwrap().unwrap();
    }
}
