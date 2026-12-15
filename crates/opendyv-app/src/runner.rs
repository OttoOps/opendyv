use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};

use opendyv_auth::resolve_credentials;
use opendyv_platform::{
    DesktopCommandExecutor, DisplayInfo, ExecutorConfig, H264ScreenCapturer, InputBackendKind, OverlayState,
    list_displays_detailed, primary_display,
};
use opendyv_protocol::{
    CommandExecutionResult, CommandKind, CommandUpdate, CommandUpdateOp, ReasoningEffort, SafetyOutcome, ServerEvent,
};
use opendyv_transceiver::{PeerConfig, SessionConfig, SkydiveSession};

pub struct RunOptions {
    pub initial_prompt: Option<String>,
    pub signaling_url: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub fps: u32,
    pub max_width: u32,
    pub dry_run: bool,
    pub no_video: bool,
    pub ice_servers: Option<Vec<String>>,
}

pub async fn run_session(opts: RunOptions) -> Result<()> {
    let creds = resolve_credentials().await?;
    info!("Authenticated via {:?} (account_id={:?})", creds.source, creds.account_id);

    let primary = if opts.dry_run {
        primary_display().unwrap_or(DisplayInfo {
            id: 0,
            name: "Primary".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary: true,
        })
    } else {
        list_displays_detailed()?.primary_for_input()?
    };
    let overlay = Arc::new(OverlayState::new());
    let executor = DesktopCommandExecutor::new(
        ExecutorConfig { dry_run: opts.dry_run, display: primary.clone(), force_backend: None },
        Arc::clone(&overlay),
    )?;
    let perfuncted = executor.backend() == InputBackendKind::LinuxPerfuncted;

    info!(
        "Platform monitor={} ({}x{}), input backend={:?}",
        primary.name,
        primary.width,
        primary.height,
        executor.backend()
    );

    let mut peer = PeerConfig::default();
    if let Some(ice_servers) = opts.ice_servers {
        peer.ice_servers = ice_servers;
    }
    let cfg = SessionConfig {
        signaling_url: opts.signaling_url,
        peer,
        model: opts.model,
        reasoning_effort: opts.reasoning_effort,
        enable_audio: true,
        enable_ink: true,
        enable_inspect: true,
        ..Default::default()
    };

    let mut session = SkydiveSession::connect(&creds, cfg).await?;
    println!("Connected to Skydive session {}", creds.redact(&session.session_id));

    // Spawn screen capture + H.264 encoder thread (if enabled).
    let (frame_tx, mut frame_rx) = mpsc::channel(4);
    let stop_capture = Arc::new(std::sync::atomic::AtomicBool::new(false));
    if !opts.no_video {
        let stop_flag = Arc::clone(&stop_capture);
        let fps = opts.fps.max(1);
        let max_width = opts.max_width;
        std::thread::spawn(move || {
            match if perfuncted {
                H264ScreenCapturer::open_display(&primary, max_width, fps)
            } else {
                H264ScreenCapturer::open_primary(max_width, fps)
            } {
                Ok(mut capturer) => {
                    let (w, h) = capturer.dimensions();
                    info!("Started H.264 screen capture at {w}x{h} @ {fps} fps");
                    let interval = Duration::from_secs_f64(1.0 / fps as f64);
                    while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                        let tick = std::time::Instant::now();
                        match capturer.capture_and_encode() {
                            Ok(frame) => {
                                let _ = frame_tx.try_send(frame);
                            }
                            Err(err) => {
                                warn!("Screen capture frame failed: {err}");
                            }
                        }
                        if let Some(rem) = interval.checked_sub(tick.elapsed()) {
                            std::thread::sleep(rem);
                        }
                    }
                }
                Err(err) => {
                    warn!("Screen capture unavailable ({err}); continuing without video stream");
                }
            }
        });
    }

    if let Some(prompt) = opts.initial_prompt {
        println!("> {prompt}");
        session.send_text(prompt).await?;
    }

    // Spawn interactive stdin prompt reader.
    let (stdin_tx, mut stdin_rx) = mpsc::channel::<String>(16);
    tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim().to_string();
            if !trimmed.is_empty() && stdin_tx.send(trimmed).await.is_err() {
                break;
            }
        }
    });

    println!("Type a prompt and press Enter (or Ctrl-C to stop):");

    let mut interrupt = std::pin::pin!(tokio::signal::ctrl_c());
    let mut deferred = VecDeque::new();
    'session: loop {
        tokio::select! {
            _ = &mut interrupt => {
                info!("Shutting down Skydive session");
                break;
            }
            Some(frame) = frame_rx.recv() => {
                if let Err(err) = session.push_video_frame(frame.annex_b, frame.duration).await {
                    warn!("Failed to push H.264 frame: {err}");
                }
            }
            Some(line) = stdin_rx.recv() => {
                if line == "/quit" || line == "/exit" {
                    break;
                }
                if line == "/clear" {
                    overlay.clear();
                    let _ = session.send_event(&opendyv_protocol::ClientEvent::AnnotationsClear {}).await;
                    continue;
                }
                if let Err(err) = session.send_text(line).await {
                    error!("Failed to send prompt: {err}");
                }
            }
            ev = next_runner_event(&mut deferred, async || session.next_event().await) => {
                let Some((event, skip_commands)) = ev else {
                    println!("Session stream closed.");
                    break;
                };
                match event {
                    ServerEvent::ComputerLabelUpdated { title, .. } => {
                        if let Some(t) = title {
                            println!("[status] {t}");
                            overlay.set_status_label(Some(t));
                        }
                    }
                    ServerEvent::ComputerCommands { batch_seq, updates } => {
                        let results = if perfuncted {
                            match run_perfuncted_batch(
                                &executor, updates, skip_commands, &mut deferred,
                                interrupt.as_mut(), async || session.next_event().await,
                            ).await {
                                Some(results) => results,
                                None => break 'session,
                            }
                        } else {
                            let mut results = Vec::new();
                            for u in &updates {
                                if u.op == CommandUpdateOp::Ready && let Some(cmd) = &u.command {
                                    let res = executor.execute(&u.id, cmd).await;
                                    println!("[cmd {}] {:?} -> ok={}", u.id, cmd.kind, res.ok);
                                    results.push(res);
                                }
                            }
                            results
                        };
                        if !results.is_empty()
                            && let Err(err) = session.send_command_results(batch_seq, results).await
                        {
                            executor.cancel_owned_input().await;
                            if perfuncted {
                                break 'session;
                            }
                            warn!("Failed to send command results: {err}");
                        }
                    }
                    ServerEvent::ComputerSafetyFinished { outcome, explanation, .. } => {
                        if outcome != SafetyOutcome::Allowed {
                            executor.cancel_owned_input().await;
                        }
                        println!("[safety] {:?}: {:?}", outcome, explanation);
                    }
                    ServerEvent::Error { code, message } => {
                        executor.cancel_owned_input().await;
                        eprintln!("[error {:?}] {:?}", code, message);
                    }
                    ServerEvent::SessionClosed { reason, message } => {
                        println!("[closed {:?}] {:?}", reason, message);
                        break;
                    }
                    other => {
                        info!("Event: {:?}", other);
                    }
                }
            }
        }
    }

    executor.cancel_owned_input().await;
    stop_capture.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = session.close().await;
    Ok(())
}

type DeferredEvents = VecDeque<(ServerEvent, bool)>;

async fn next_runner_event(
    deferred: &mut DeferredEvents,
    mut next_event: impl AsyncFnMut() -> Option<ServerEvent>,
) -> Option<(ServerEvent, bool)> {
    match deferred.pop_front() {
        Some(event) => Some(event),
        None => next_event().await.map(|event| (event, false)),
    }
}

fn interrupts_input(event: &ServerEvent) -> bool {
    match event {
        ServerEvent::ComputerCommands { updates, .. } => updates.iter().any(|u| {
            u.op == CommandUpdateOp::Cancelled
                || (u.op == CommandUpdateOp::Ready && u.command.as_ref().is_some_and(|cmd| stops_input(&cmd.kind)))
        }),
        ServerEvent::ComputerSafetyFinished { outcome, .. } => *outcome != SafetyOutcome::Allowed,
        ServerEvent::Error { .. } => true,
        _ => false,
    }
}

fn stops_input(kind: &CommandKind) -> bool {
    matches!(kind, CommandKind::Stop | CommandKind::Hangup | CommandKind::CancelConfirmation)
}

fn skipped_command(command_id: String, reason: &str) -> CommandExecutionResult {
    CommandExecutionResult { command_id, ok: false, error: Some(reason.into()), output: None, timing: None }
}

async fn run_perfuncted_batch(
    executor: &DesktopCommandExecutor,
    updates: Vec<CommandUpdate>,
    skip_commands: bool,
    deferred: &mut DeferredEvents,
    mut interrupt: Pin<&mut impl Future>,
    mut next_event: impl AsyncFnMut() -> Option<ServerEvent>,
) -> Option<Vec<CommandExecutionResult>> {
    let mut results = Vec::new();
    let mut skip = (skip_commands || updates.iter().any(|u| u.op == CommandUpdateOp::Cancelled))
        .then_some("input batch cancelled");
    if skip.is_some() {
        executor.cancel_owned_input().await;
    }
    for update in updates {
        let Some(cmd) = update.command.filter(|_| update.op == CommandUpdateOp::Ready) else { continue };
        if let Some(reason) = skip {
            if stops_input(&cmd.kind) {
                // An earlier batch has already stopped. Acknowledge this
                // control command without executing any queued input.
                results.push(executor.execute(&update.id, &cmd).await);
            } else {
                results.push(skipped_command(update.id, reason));
            }
            continue;
        }
        let (cancel, signal) = watch::channel(false);
        let mut action = std::pin::pin!(executor.execute_cancellable(&update.id, &cmd, Some(&signal)));
        loop {
            tokio::select! {
                biased;
                _ = &mut interrupt => {
                    cancel.send_replace(true);
                    action.await;
                    return None;
                }
                event = next_event() => {
                    let Some(event) = event else {
                        cancel.send_replace(true);
                        action.await;
                        return None;
                    };
                    if matches!(event, ServerEvent::SessionClosed { .. }) || deferred.len() >= 256 {
                        cancel.send_replace(true);
                        action.await;
                        return None;
                    }
                    let stop = interrupts_input(&event);
                    deferred.push_back((event, stop));
                    if stop {
                        cancel.send_replace(true);
                        action.await;
                        executor.cancel_owned_input().await;
                        skip = Some("input batch cancelled by the server");
                        results.push(skipped_command(update.id.clone(), "input command cancelled by the server"));
                        break;
                    }
                }
                result = &mut action => {
                    println!("[cmd {}] {:?} -> ok={}", update.id, cmd.kind, result.ok);
                    if !result.ok || stops_input(&cmd.kind) {
                        executor.cancel_owned_input().await;
                        skip = Some("input command skipped after a failure or stop");
                    }
                    results.push(result);
                    break;
                }
            }
        }
        if skip.is_some() {
            for (_, skip) in deferred.iter_mut() {
                *skip = true;
            }
        }
    }
    Some(results)
}
