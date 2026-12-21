mod resources;

use std::collections::BTreeSet;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::ErrorKind;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use clap::ValueEnum;
use opendyv_lab::fiducial::{Channel, Pattern};
use opendyv_lab::mock::{MockPeer, MockServer};
use opendyv_lab::record::{Event, Modifiers, Record};
use opendyv_protocol::{CommandBody, CommandKind, VIDEO_TRACK_ID};
use webrtc::peer_connection::RTCPeerConnectionState;

use super::{LiveSession, expect_closed, ready, results_complete, with_mocks};
use crate::capture::{compare, compare_cells_tolerant};
use crate::expect::{self, LogTail};
use crate::input_verify::{self, InputSession, assert_no_trailing_events_via_barrier, send_lab_marker};
use crate::supervisor::{Supervisor, deadline};
use crate::{Context, H264_CELL_TOLERANCE, HEIGHT, WIDTH, wayland};

#[derive(Clone, Copy)]
enum Target {
    Live(Channel),
    DryRestart,
}

const TARGETS: [Target; 4] =
    [Target::Live(Channel::Red), Target::Live(Channel::Green), Target::Live(Channel::Blue), Target::DryRestart];

impl Target {
    fn name(self) -> &'static str {
        match self {
            Self::Live(Channel::Red) => "ghost-red",
            Self::Live(Channel::Green) => "ghost-green",
            Self::Live(Channel::Blue) => "ghost-blue",
            Self::DryRestart => "dry-restart",
        }
    }

    fn peer(self) -> MockPeer {
        let base = Pattern::new(WIDTH, HEIGHT).unwrap();
        let pattern = match self {
            Self::Live(channel) => base.flip_channel(channel),
            Self::DryRestart => base,
        };
        let peer = MockPeer::inspecting_frames(Arc::new(move |frame| {
            let comparison = compare_cells_tolerant(frame.rgb, &pattern, H264_CELL_TOLERANCE)?;
            ensure!(comparison.matches(), "{} frame {}: {comparison}", self.name(), frame.index);
            Ok(())
        }));
        match self {
            Self::Live(Channel::Blue) => peer.with_ice_failure_timeout(Duration::from_secs(2)),
            _ => peer,
        }
    }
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
    let mut check_outer = |sup: &mut Supervisor, phase| -> Result<()> {
        assert_no_trailing_events_via_barrier(sup, &mut outer, wait, "outer desktop", &mut sync_outer)?;
        ensure!(outer_hash(sup, context, phase)? == before, "outer screen hash changed during {phase}");
        Ok(())
    };
    let peers = TARGETS.map(Target::peer);
    with_mocks(wait, &peers, None, |runtime, servers, token| {
        let start = |sup: &mut Supervisor, i: usize| {
            let session = LiveSession::new(runtime, &peers[i], wait);
            Ghost::start(sup, context, &root, TARGETS[i], session, &servers[i], token)
                .with_context(|| format!("starting {}", TARGETS[i].name()))
        };
        let mut ghosts = vec![start(supervisor, 0)?, start(supervisor, 1)?, start(supervisor, 2)?];
        check_live(supervisor, &root, &ghosts, &outer_children)?;
        for ghost in &mut ghosts {
            send_lab_marker(&ghost.barrier, 0)?;
            check_startup(supervisor, &mut ghost.log, wait)
                .with_context(|| format!("{} input baseline", ghost.name))?;
        }
        resources::measure(supervisor, &ghosts, context.say)?;
        for i in 0..ghosts.len() {
            let ghost = &mut ghosts[i];
            input_verify::verify_input_commands(
                supervisor,
                &mut ghost.log,
                &mut ghost.session,
                wait,
                ghost.name,
                context.say,
            )?;
            barriers(supervisor, &mut ghosts)?;
        }
        check_outer(supervisor, "live")?;
        check_live(supervisor, &root, &ghosts, &outer_children)?;
        (context.say)("three live ghosts: each peer's input reached only its own target");

        let victim = ghosts.pop().unwrap();
        let seen = victim.session.peer.observation();
        ensure!(
            !seen.connection_failed && seen.connection_state == Some(RTCPeerConnectionState::Connected),
            "victim was not connected before SIGKILL"
        );
        supervisor.kill_daemon(victim.pid, deadline(wait)?)?;
        ensure!(victim.dir.is_dir(), "missing stale directory after SIGKILL");
        ensure!(!children()?.is_disjoint(&victim.pids), "did not adopt the killed ghost's supervisor");
        check_outer(supervisor, "killed")?;
        ghosts.push(start(supervisor, 3)?);
        victim.wait_gone(supervisor)?;
        let packets = victim.session.peer.observation().video[0].rtp_packets;
        check_live(supervisor, &root, &ghosts, &outer_children)?;
        ghosts.last_mut().unwrap().dry_run(supervisor)?;
        barriers(supervisor, &mut ghosts)?;
        for (i, key) in ["r", "g"].into_iter().enumerate() {
            let ghost = &mut ghosts[i];
            ghost.session.execute_dsl_ok(supervisor, "after-recovery", &format!("press {key}"))?;
            let code = format!("Key{}", key.to_ascii_uppercase());
            input_verify::expect_key_tap(supervisor, &mut ghost.log, wait, &code, key, Some(key))?;
            barriers(supervisor, &mut ghosts)?;
        }
        let mut restart = ghosts.pop().unwrap();
        restart.stop(supervisor)?;
        restart.wait_gone(supervisor)?;
        (context.say)("dry-run: zero ghost EIS connections and zero input events");
        victim.verify_disconnect(supervisor, packets)?;
        check_live(supervisor, &root, &ghosts, &outer_children)?;
        check_outer(supervisor, "recovered")?;
        (context.say)("SIGKILL recovery: stale ghost gone, both siblings still streaming and accepting isolated input");
        for ghost in &mut ghosts {
            ghost.stop(supervisor)?;
            ghost.wait_gone(supervisor)?;
        }
        Ok(())
    })?;
    for (target, peer) in TARGETS.iter().zip(peers) {
        let seen = peer.observation();
        ensure!(seen.video.len() == 1, "{}: expected one ghost stream", target.name());
        let video = &seen.video[0];
        ensure!(
            video.closed && video.frames > 0 && video.error_count == 0,
            "{}: incomplete or invalid ghost stream: {video:?}",
            target.name()
        );
        (context.say)(&format!("{}: all {} decoded frames match its fiducial", target.name(), video.frames));
    }
    check_outer(supervisor, "teardown")?;
    ensure!(sessions(&root)?.is_empty(), "ghost runtime directories remain");
    supervisor
        .wait_for(wait, "ghost descendants to exit", |_, _| Ok(children()?.is_subset(&outer_children).then_some(())))?;
    (context.say)("no ghost processes or runtime directories remain");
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

fn sessions(root: &Path) -> Result<BTreeSet<PathBuf>> {
    match fs::read_dir(root) {
        Ok(entries) => entries.map(|entry| Ok(entry?.path())).collect(),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(err) => Err(err.into()),
    }
}

fn check_live(supervisor: &mut Supervisor, root: &Path, ghosts: &[Ghost], outer: &BTreeSet<i32>) -> Result<()> {
    let mut expected = outer.clone();
    expected.extend(ghosts.iter().map(|g| g.pid));
    ensure!(children()?.is_subset(&expected), "unexpected adopted descendants with {} live ghosts", ghosts.len());
    let dirs = sessions(root)?;
    ensure!(dirs == ghosts.iter().map(|g| g.dir.clone()).collect(), "unexpected ghost directories: {dirs:?}");
    let after = Instant::now();
    for ghost in ghosts {
        ensure!(resources::process_tree(ghost.pid)? == ghost.pids, "{} process tree changed", ghost.name);
        ghost.fresh_frame(supervisor, after)?;
    }
    Ok(())
}

fn check_startup(supervisor: &mut Supervisor, log: &mut LogTail, wait: Duration) -> Result<()> {
    let mut entered = false;
    let mut modifiers = false;
    let record = log.wait(supervisor, wait, "ghost input baseline", |event| {
        match event {
            Event::Presented { .. } => {}
            Event::Modifiers(Modifiers { shift: false, ctrl: false, alt: false, super_key: false }) if !modifiers => {
                modifiers = true
            }
            Event::Enter { x: 100.0, y: 100.0 } if !entered => entered = true,
            _ => return true,
        }
        false
    })?;
    ensure!(matches!(record.event, Event::Marker { id: 0 }), "unexpected startup input: {:?}", record.event);
    Ok(())
}

fn barriers(supervisor: &mut Supervisor, ghosts: &mut [Ghost]) -> Result<()> {
    for ghost in ghosts {
        ghost.barrier(supervisor)?;
    }
    Ok(())
}

struct Ghost<'a> {
    name: &'static str,
    pid: i32,
    pids: BTreeSet<i32>,
    dir: PathBuf,
    session: LiveSession<'a>,
    log: LogTail,
    log_path: PathBuf,
    barrier: PathBuf,
    listener: Option<UnixListener>,
}

impl<'a> Ghost<'a> {
    fn start(
        supervisor: &mut Supervisor,
        context: &Context,
        root: &Path,
        target: Target,
        session: LiveSession<'a>,
        server: &MockServer,
        token: &str,
    ) -> Result<Self> {
        let wait = context.timeout;
        let name = target.name();
        let log_path = supervisor.dir().join(format!("{name}.jsonl"));
        let barrier = root.parent().context("missing outer runtime")?.join(format!("{name}.sock"));
        let mut command = vec![
            context.lab_bin.to_str().context("invalid lab path")?,
            "--backend",
            "wayland",
            "--log",
            log_path.to_str().context("invalid log path")?,
            "--barrier-sock",
            barrier.to_str().context("invalid socket path")?,
        ];
        let value;
        if let Target::Live(channel) = target {
            value = channel.to_possible_value().unwrap();
            command.extend(["--flip-channel", value.get_name()]);
        }
        let launch = shlex::try_join(command)?;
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
        let dry_run = matches!(target, Target::DryRestart);
        if dry_run {
            args.push("--dry-run");
        }
        let previous = sessions(root)?;
        let pid = supervisor.start_with(name, context.app_bin, args, &[("OPENDYV_ACCESS_TOKEN", token)], None)?;
        let dir = supervisor.wait_for(wait, "new ghost runtime directory", |_, _| {
            Ok(sessions(root)?.difference(&previous).next().cloned())
        })?;
        let listener = if dry_run {
            let listener = UnixListener::bind(dir.join("eis")).context("dry-run created a ghost EIS socket")?;
            listener.set_nonblocking(true)?;
            Some(listener)
        } else {
            None
        };
        expect::presented(supervisor, &mut LogTail::new(&log_path), wait, (WIDTH, HEIGHT))?;
        let log = LogTail::new(&log_path);
        ensure!(dir.join("eis").symlink_metadata()?.file_type().is_socket(), "missing ghost EIS socket");
        supervisor
            .wait_for(wait, "ghost DataChannel", |_, _| Ok(session.peer.observation().channel_opened.then_some(())))?;
        let pids = resources::process_tree(pid)?;
        ensure!(pids.len() >= 5, "{name}: missing CLI, supervisor, bus, compositor or lab target: {pids:?}");
        let ghost = Self { name, pid, pids, dir, session, log, log_path, barrier, listener };
        ghost.fresh_frame(supervisor, Instant::now())?;
        Ok(ghost)
    }

    fn fresh_frame(&self, supervisor: &mut Supervisor, after: Instant) -> Result<()> {
        supervisor.wait_for(self.session.wait, &format!("fresh {} frame", self.name), |_, _| {
            let seen = self.session.peer.observation();
            let Some(video) = seen.video.first() else { return Ok(None) };
            ensure!(
                seen.video.len() == 1 && video.track_id == VIDEO_TRACK_ID && !video.closed,
                "expected one live screen track"
            );
            ensure!(video.error_count == 0, "{}: {:?}", self.name, video.errors);
            Ok(video.latest_frame_first_rtp_at.is_some_and(|t| t > after).then_some(()))
        })
    }

    fn barrier(&mut self, supervisor: &mut Supervisor) -> Result<()> {
        assert_no_trailing_events_via_barrier(supervisor, &mut self.log, self.session.wait, self.name, &mut |_, id| {
            send_lab_marker(&self.barrier, id)
        })
    }

    fn dry_run(&mut self, supervisor: &mut Supervisor) -> Result<()> {
        let updates = input_verify::all_desktop_input_commands().into_iter().map(|(id, cmd)| ready(id, cmd)).collect();
        self.session.commands(supervisor, updates)?;
        self.fresh_frame(supervisor, Instant::now())
    }

    fn stop(&mut self, supervisor: &mut Supervisor) -> Result<()> {
        self.barrier(supervisor)?;
        let child = supervisor.expect_daemon_exit(self.pid)?;
        let until = deadline(self.session.wait)?;
        self.session.send_commands(vec![ready("stop", CommandBody::empty(CommandKind::Stop))])?;
        supervisor.finish_expected_daemon(child, until)?;
        expect_closed(supervisor, self.session.peer, self.pid, until)?;
        ensure!(
            results_complete(&self.session.peer.observation(), 0, &self.session.ids)?,
            "missing ghost command results"
        );
        if let Some(listener) = &self.listener {
            ensure!(
                matches!(listener.accept(), Err(err) if err.kind() == ErrorKind::WouldBlock),
                "dry-run connected to ghost EIS"
            );
            for line in fs::read_to_string(&self.log_path)?.lines() {
                let event = Record::parse_line(line)?.event;
                ensure!(matches!(event, Event::Presented { .. } | Event::Marker { .. }), "dry-run input: {event:?}");
            }
        }
        Ok(())
    }

    fn verify_disconnect(&self, supervisor: &mut Supervisor, packets: usize) -> Result<()> {
        supervisor.wait_for(self.session.wait, "killed ghost to fail ICE and drain video", |_, _| {
            let seen = self.session.peer.observation();
            let video = &seen.video[0];
            ensure!(video.rtp_packets == packets, "{} still streamed after recovery", self.name);
            Ok((seen.connection_failed && seen.channel_closed && video.closed).then_some(()))
        })
    }

    fn wait_gone(&self, supervisor: &mut Supervisor) -> Result<()> {
        supervisor.wait_for(self.session.wait, &format!("{} cleanup", self.name), |_, _| {
            for pid in &self.pids {
                if Path::new(&format!("/proc/{pid}")).try_exists()? {
                    return Ok(None);
                }
            }
            Ok((!self.dir.try_exists()?).then_some(()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_rejects_input_even_before_the_first_frame() {
        let dir = crate::TestDir::new();
        let path = dir.join("startup.jsonl");
        let mut supervisor = Supervisor::new(&dir, Default::default()).unwrap();
        let mut check = |events: Vec<Event>| {
            let records: String = events.into_iter().map(|event| Record { t_us: 0, event }.to_line()).collect();
            fs::write(&path, records).unwrap();
            check_startup(&mut supervisor, &mut LogTail::new(&path), Duration::from_secs(1))
        };
        let frame = Event::Presented { width: WIDTH, height: HEIGHT, scale: 1.0 };
        let baseline = Event::Marker { id: 0 };
        let motion = Event::Motion { x: 320.0, y: 240.0 };
        check(vec![frame.clone(), Event::Enter { x: 100.0, y: 100.0 }, baseline.clone()]).unwrap();
        assert!(check(vec![motion.clone(), frame.clone(), baseline.clone()]).is_err());
        assert!(check(vec![frame, motion, baseline]).is_err());
    }
}
