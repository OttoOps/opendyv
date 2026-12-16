use std::collections::BTreeSet;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::ErrorKind;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use opendyv_lab::fiducial::{Frame, Pattern};
use opendyv_lab::mock::MockPeer;
use opendyv_lab::record::{Event, Record};
use opendyv_protocol::{CommandBody, CommandKind};

use super::{LiveSession, expect_closed, ready, results_complete, verify_frame, with_mock};
use crate::capture::{compare, compare_cells_tolerant};
use crate::expect::{self, LogTail};
use crate::input_verify::{self, assert_no_trailing_events_via_barrier, send_lab_marker};
use crate::supervisor::{Supervisor, deadline};
use crate::{Context, H264_CELL_TOLERANCE, HEIGHT, WIDTH, wayland};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Run {
    Live,
    Kill,
    DryRestart,
}

pub fn run(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
    let wait = context.timeout;
    let (runtime, input, _relay) = wayland::start(supervisor, context)?;
    let bridge = input.start_bridge(runtime.join("outer-eis"))?;
    supervisor.set_env("LIBEI_SOCKET", "outer-eis");
    let (mut outer, barrier) = wayland::start_target(supervisor, context, true)?;
    let mut sync_outer = |sup: &mut Supervisor, id| {
        let (connections, _) = bridge.sync_snapshot(sup, wait)?;
        ensure!(connections == 0, "outer EIS received {connections} connections");
        input.sync(sup)?;
        send_lab_marker(&barrier, id)
    };
    sync_outer(supervisor, 0)?;
    outer.wait(supervisor, wait, "outer desktop baseline", |event| matches!(event, Event::Marker { id: 0 }))?;
    let before = outer_hash(supervisor, context, "before")?;
    let root = runtime.join(format!("opendyv-{}", runtime.metadata()?.uid()));
    let outer_children = children()?;
    for run in [Run::Live, Run::Kill, Run::DryRestart] {
        exercise(supervisor, context, &root, run).with_context(|| format!("ghost {run:?}"))?;
        assert_no_trailing_events_via_barrier(supervisor, &mut outer, wait, "outer desktop", &mut sync_outer)?;
        ensure!(outer_hash(supervisor, context, &format!("{run:?}"))? == before, "outer screen hash changed");
        if run == Run::Kill {
            ensure!(sessions(&root)?.len() == 1, "expected one stale ghost after SIGKILL");
            ensure!(!children()?.is_subset(&outer_children), "expected to adopt the stale ghost supervisor");
        } else {
            ensure!(sessions(&root)?.is_empty(), "ghost runtime directories remain after {run:?}");
            supervisor.wait_for(wait, "ghost descendants to exit", |_, _| {
                Ok(children()?.is_subset(&outer_children).then_some(()))
            })?;
            (context.say)(&format!("{run:?}: no ghost processes or runtime directories remain"));
        }
    }
    (context.say)(&format!("outer desktop: zero input events or EIS connections, unchanged screen hash {before:x}"));
    Ok(())
}

pub(super) fn outer_hash(supervisor: &mut Supervisor, context: &Context, name: &str) -> Result<u64> {
    let path = supervisor.dir().join(format!("outer-{name}.ppm"));
    let frame = wayland::capture_screen(supervisor, deadline(context.timeout)?, &path)?;
    let comparison = compare(&frame, &Pattern::new(WIDTH, HEIGHT).unwrap().inverted())?;
    ensure!(comparison.matches(), "outer desktop: {comparison}");
    let mut hash = DefaultHasher::new();
    fs::read(path)?.hash(&mut hash);
    Ok(hash.finish())
}

pub(super) fn children() -> Result<BTreeSet<i32>> {
    let children = fs::read_to_string("/proc/thread-self/children")?;
    Ok(children.split_whitespace().map(str::parse).collect::<Result<_, _>>()?)
}

fn sessions(root: &Path) -> Result<Vec<PathBuf>> {
    fs::read_dir(root)?.map(|entry| Ok(entry?.path())).collect()
}

fn check_frame(frame: &Frame) -> Result<()> {
    let comparison = compare_cells_tolerant(frame, &Pattern::new(WIDTH, HEIGHT).unwrap(), H264_CELL_TOLERANCE)?;
    ensure!(comparison.matches(), "expected ghost fiducial: {comparison}");
    Ok(())
}

fn exercise(supervisor: &mut Supervisor, context: &Context, root: &Path, run: Run) -> Result<()> {
    let wait = context.timeout;
    let name = format!("ghost-{run:?}");
    let log_path = supervisor.dir().join(format!("{name}.jsonl"));
    let barrier = root.parent().context("missing outer runtime")?.join(format!("{name}.sock"));
    let launch = shlex::try_join([
        context.lab_bin.to_str().context("invalid lab path")?,
        "--backend",
        "wayland",
        "--log",
        log_path.to_str().context("invalid log path")?,
        "--barrier-sock",
        barrier.to_str().context("invalid socket path")?,
    ])?;
    let stale = if run == Run::DryRestart { sessions(root)? } else { Vec::new() };
    let peer = MockPeer::checking_frames(check_frame);
    with_mock(wait, peer.clone(), None, |runtime, server, peer, token| {
        let backend = server.backend_base_url();
        let mut args = vec![
            "run",
            "--ghost",
            "--ghost-size",
            "1280x720",
            "--launch",
            &launch,
            "--no-audio",
            "--no-ice-servers",
            "--backend-url",
            &backend,
        ];
        if run == Run::DryRestart {
            args.push("--dry-run");
        }
        let pid = supervisor.start_with(&name, context.app_bin, args, &[("OPENDYV_ACCESS_TOKEN", token)], None)?;
        let listener = if run == Run::DryRestart {
            let dir = supervisor.wait_for(wait, "new ghost runtime directory", |_, _| {
                Ok(sessions(root)?.into_iter().find(|dir| !stale.contains(dir)))
            })?;
            let listener = UnixListener::bind(dir.join("eis")).context("dry-run created a ghost EIS socket")?;
            listener.set_nonblocking(true)?;
            Some(listener)
        } else {
            None
        };
        let mut log = LogTail::new(&log_path);
        expect::presented(supervisor, &mut log, wait, (WIDTH, HEIGHT))?;
        let dirs = sessions(root)?;
        ensure!(dirs.len() == 1, "expected one active ghost, found {dirs:?}");
        ensure!(dirs[0].join("eis").symlink_metadata()?.file_type().is_socket(), "missing ghost EIS socket");
        supervisor.wait_for(wait, "ghost DataChannel", |_, _| Ok(peer.observation().channel_opened.then_some(())))?;
        verify_frame(supervisor, context, peer)?;
        if run == Run::Kill {
            return supervisor.kill_daemon(pid, deadline(wait)?);
        }
        let mut session = LiveSession { runtime, peer, wait, batch: 0, ids: Vec::new() };
        if run == Run::Live {
            input_verify::verify_input_commands(supervisor, &mut log, &mut session, wait, &name, context.say)?;
        } else {
            let updates =
                input_verify::all_desktop_input_commands().into_iter().map(|(id, cmd)| ready(id, cmd)).collect();
            session.commands(supervisor, updates)?;
        }
        verify_frame(supervisor, context, peer)?;
        assert_no_trailing_events_via_barrier(supervisor, &mut log, wait, &name, &mut |_, id| {
            send_lab_marker(&barrier, id)
        })?;
        let child = supervisor.expect_daemon_exit(pid)?;
        let until = deadline(wait)?;
        session.send_commands(vec![ready("stop", CommandBody::empty(CommandKind::Stop))])?;
        supervisor.finish_expected_daemon(child, until)?;
        expect_closed(supervisor, peer, pid, until)?;
        ensure!(results_complete(&peer.observation(), 0, &session.ids)?, "missing ghost command results");
        if let Some(listener) = listener {
            ensure!(
                matches!(listener.accept(), Err(err) if err.kind() == ErrorKind::WouldBlock),
                "dry-run connected to ghost EIS"
            );
            for line in fs::read_to_string(&log_path)?.lines() {
                let event = Record::parse_line(line)?.event;
                ensure!(matches!(event, Event::Presented { .. } | Event::Marker { .. }), "dry-run input: {event:?}");
            }
            (context.say)("dry-run: zero ghost EIS connections and zero input events");
        }
        Ok(())
    })?;
    let seen = peer.observation();
    ensure!(seen.video.len() == 1, "expected one ghost stream");
    let video = &seen.video[0];
    ensure!(
        video.closed && video.frames > 0 && video.error_count == 0,
        "incomplete or invalid ghost stream: {video:?}"
    );
    (context.say)(&format!("{run:?}: all {} decoded frames match the ghost", video.frames));
    Ok(())
}
