use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use opendyv_lab::fiducial::{Frame, Rgb};
use opendyv_lab::mock::{MockConfig, MockPeer, MockServer, PeerAction};
use opendyv_lab::record::{Button, Event, Record};
use opendyv_lab::{glyphs, notes};
use opendyv_protocol::{ClientEvent, CloseReason, CommandBody, CommandKind, CommandUpdate, parse_dsl_line};
use serde_json::{Value, json};
use tokio::runtime::Runtime;
use tokio::time::timeout;

use super::ghost::{children, outer_hash};
use super::{ready, synthetic_token};
use crate::expect::LogTail;
use crate::input_verify::{assert_no_trailing_events_via_barrier, send_lab_marker};
use crate::supervisor::{ExpectedDaemon, Supervisor, deadline};
use crate::{Context, wayland};

const ORIGINAL: &str = "Plan";
const NOTES: &str = "notes.txt";
const APP_LOG: &str = "app/state/opendyv-lab-notes.jsonl";
const LANDLOCK_ABI: i64 = 9;
const BAND_ROWS: (u32, u32) = (16, 144);
const BAND_INSET: u32 = 32;
const BAND_TOLERANCE: i32 = 24;

type Marker<'a> = &'a mut dyn FnMut(&mut Supervisor, u64) -> Result<()>;

pub fn run(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
    let wait = context.timeout;
    let (runtime, input, _relay) = wayland::start(supervisor, context)?;
    let bridge = input.start_bridge(runtime.join("outer-eis"))?;
    supervisor.set_env("LIBEI_SOCKET", "outer-eis");
    let (mut log, barrier) = wayland::start_target(supervisor, context, true)?;
    let mut sync_outer = |sup: &mut Supervisor, id| {
        let (connections, _) = bridge.sync_snapshot(sup, wait)?;
        ensure!(connections == 0, "outer EIS received {connections} connections");
        input.sync(sup)?;
        send_lab_marker(&barrier, id)
    };
    sync_outer(supervisor, 0)?;
    log.wait(supervisor, wait, "outer desktop baseline", |event| matches!(event, Event::Marker { id: 0 }))?;
    let hash = outer_hash(supervisor, context, "before")?;
    let lab = Lab::new(supervisor, context, &runtime)?;
    let mut outer = Outer { log, hash, marker: &mut sync_outer, children: children()? };
    if let Err(missing) = confinement() {
        refusal(supervisor, &lab, &mut outer, &missing)?;
        (context.gap)(&format!(
            "live fork branches need Landlock ABI {LANDLOCK_ABI} and a writable cgroup v2 ({missing}); only the \
             fail-closed refusal ran"
        ));
        return Ok(());
    }
    compare(supervisor, &lab, &mut outer).context("three-branch comparison")?;
    discard(supervisor, &lab, &mut outer).context("discard all")?;
    stop(supervisor, &lab, &mut outer).context("stop all")?;
    crash(supervisor, &lab, &mut outer).context("SIGKILL and restart")?;
    measure(supervisor, &lab, &mut outer).context("measurements")?;
    (context.say)(&format!("outer desktop: zero input events or EIS connections, unchanged screen hash {hash:x}"));
    Ok(())
}

fn confinement() -> Result<(), String> {
    // SAFETY: a null attribute with size 0 and the version flag only queries the Landlock ABI.
    let abi = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<u8>(), 0usize, 1u32) };
    if abi < LANDLOCK_ABI {
        return Err(if abi < 0 { "Landlock is off".into() } else { format!("Landlock ABI {abi}") });
    }
    let own = fs::read_to_string("/proc/self/cgroup").map_err(|err| err.to_string())?;
    let own = own.lines().find_map(|line| line.strip_prefix("0::")).ok_or("no cgroup v2 membership")?;
    let probe = Path::new("/sys/fs/cgroup").join(own.trim_start_matches('/')).join("opendyv-lab-probe");
    fs::create_dir(&probe).map_err(|err| format!("read-only cgroup: {err}"))?;
    let kill = probe.join("cgroup.kill").exists();
    fs::remove_dir(&probe).map_err(|err| err.to_string())?;
    if kill { Ok(()) } else { Err("no cgroup.kill".into()) }
}

struct Lab<'a> {
    context: &'a Context<'a>,
    base: PathBuf,
    workspace: PathBuf,
    storage: PathBuf,
    ghosts: PathBuf,
    launch: String,
    original: Tree,
}

type Tree = BTreeMap<String, Option<Vec<u8>>>;

fn tree(root: &Path) -> Result<Tree> {
    fn walk(root: &Path, dir: &Path, out: &mut Tree) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let name = path.strip_prefix(root)?.to_str().context("non-UTF-8 path")?.to_owned();
            let meta = path.symlink_metadata()?;
            if meta.is_dir() {
                out.insert(name, None);
                walk(root, &path, out)?;
            } else {
                ensure!(meta.is_file(), "unexpected file type at {}", path.display());
                out.insert(name, Some(fs::read(&path)?));
            }
        }
        Ok(())
    }
    let mut out = Tree::new();
    walk(root, root, &mut out)?;
    Ok(out)
}

impl<'a> Lab<'a> {
    fn new(supervisor: &mut Supervisor, context: &'a Context<'a>, runtime: &Path) -> Result<Self> {
        let base = supervisor.dir().join("fork");
        let workspace = base.join("workspace");
        fs::create_dir_all(workspace.join("docs"))?;
        fs::write(workspace.join(NOTES), ORIGINAL)?;
        fs::write(workspace.join("data.bin"), [0u8, 255, 7, 42])?;
        fs::write(workspace.join("docs/brief.txt"), "Keep the plan short.\n")?;
        let lab = context.lab_bin.to_str().context("invalid lab path")?;
        let launch = format!("{} --backend wayland --notes {{workspace}}/{NOTES}", shlex::try_quote(lab)?);
        Ok(Self {
            context,
            storage: base.join("storage"),
            ghosts: runtime.join(format!("opendyv-{}", runtime.metadata()?.uid())),
            original: tree(&workspace)?,
            workspace,
            base,
            launch,
        })
    }

    fn say(&self, line: &str) {
        (self.context.say)(line);
    }

    fn wait(&self) -> Duration {
        self.context.timeout
    }

    fn ghost_dirs(&self) -> Result<Vec<PathBuf>> {
        match fs::read_dir(&self.ghosts) {
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            dirs => dirs?
                .filter_map(|entry| entry.map(|entry| entry.path()).ok())
                .filter(|path| path.file_name().is_some_and(|name| name.to_string_lossy().starts_with("ghost-")))
                .map(Ok)
                .collect(),
        }
    }

    fn workspaces(&self) -> Result<Vec<PathBuf>> {
        match fs::read_dir(&self.storage) {
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            dirs => dirs?
                .filter_map(|entry| entry.map(|entry| entry.path()).ok())
                .filter(|path| {
                    path.file_name().is_some_and(|name| name.to_string_lossy().starts_with(".opendyv-fork-"))
                })
                .map(Ok)
                .collect(),
        }
    }

    fn apps(&self, supervisor: &mut Supervisor, count: usize) -> Result<Vec<PathBuf>> {
        supervisor.wait_for(self.wait(), &format!("{count} presented ghost notes windows"), |_, _| {
            let mut ready = Vec::new();
            for ghost in self.ghost_dirs()? {
                if records(&ghost.join(APP_LOG))?
                    .iter()
                    .any(|r| matches!(r.event, Event::Presented { width: 1280, height: 720, .. }))
                {
                    ready.push(ghost);
                }
            }
            Ok((ready.len() == count).then_some(ready))
        })
    }

    fn unchanged(&self) -> Result<()> {
        ensure!(tree(&self.workspace)? == self.original, "the original workspace changed");
        Ok(())
    }

    fn sha256(&self, supervisor: &mut Supervisor, bytes: &[u8]) -> Result<String> {
        let path = self.base.join("hash-input");
        fs::write(&path, bytes)?;
        let output = supervisor.run("sha256sum", [&path], deadline(self.wait())?)?;
        fs::remove_file(path)?;
        output.stdout_text().split_whitespace().next().map(str::to_owned).context("no sha256sum output")
    }

    fn preview(&self, supervisor: &mut Supervisor, text: &str) -> Result<String> {
        self.sha256(supervisor, &notes::rgba(text, false))
    }
}

fn records(path: &Path) -> Result<Vec<Record>> {
    match fs::read_to_string(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        text => text?.lines().map(|line| Ok(Record::parse_line(line)?)).collect(),
    }
}

fn typed(records: &[Record]) -> String {
    let mut ctrl = false;
    let mut out = String::new();
    for record in records {
        match &record.event {
            Event::Modifiers(modifiers) => ctrl = modifiers.ctrl,
            Event::Key { .. } if ctrl => {}
            Event::Key { key, pressed: true, .. } if key == "Enter" => out.push('\n'),
            Event::Key { text: Some(text), pressed: true, .. } if !text.chars().any(char::is_control) => {
                out.push_str(text)
            }
            _ => {}
        }
    }
    out
}

struct Outer<'a> {
    log: LogTail,
    hash: u64,
    marker: Marker<'a>,
    children: BTreeSet<i32>,
}

impl Outer<'_> {
    fn settled(&mut self, supervisor: &mut Supervisor, lab: &Lab, phase: &str) -> Result<()> {
        let wait = lab.wait();
        assert_no_trailing_events_via_barrier(supervisor, &mut self.log, wait, phase, self.marker)?;
        ensure!(outer_hash(supervisor, lab.context, phase)? == self.hash, "outer screen hash changed in {phase}");
        lab.unchanged().with_context(|| format!("after {phase}"))?;
        supervisor.wait_for(wait, &format!("{phase} to leave no ghosts, workspaces or processes"), |_, _| {
            Ok((lab.ghost_dirs()?.is_empty()
                && lab.workspaces()?.is_empty()
                && fs::read_dir(&lab.storage).map_or(true, |mut dir| dir.next().is_none())
                && children()?.is_subset(&self.children))
            .then_some(()))
        })?;
        lab.say(&format!("{phase}: original unchanged; no ghosts, workspaces or processes left; outer untouched"));
        Ok(())
    }
}

struct Peers {
    runtime: Runtime,
    token: String,
    mocks: Vec<(MockServer, MockPeer)>,
    batch: u64,
    wait: Duration,
}

impl Peers {
    fn start(count: usize, wait: Duration) -> Result<Self> {
        Self::with(std::iter::repeat_with(MockPeer::new).take(count).collect(), wait)
    }

    fn with(peers: Vec<MockPeer>, wait: Duration) -> Result<Self> {
        let token = synthetic_token()?;
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        let mut mocks = Vec::new();
        for peer in peers {
            let server = runtime.block_on(MockServer::start(MockConfig {
                answerer: Arc::new(peer.clone()),
                expected_token: Some(token.clone()),
                ..Default::default()
            }))?;
            mocks.push((server, peer));
        }
        Ok(Self { runtime, token, mocks, batch: 0, wait })
    }

    fn url(&self, peer: usize) -> String {
        self.mocks[peer].0.signaling_url()
    }

    fn peer(&self, peer: usize) -> &MockPeer {
        &self.mocks[peer].1
    }

    fn act(&self, peer: usize, actions: Vec<PeerAction>) -> Result<()> {
        let peer = self.peer(peer);
        self.runtime.block_on(async { timeout(self.wait, peer.act(actions)).await? })
    }

    fn send(&mut self, peer: usize, lines: &[&str]) -> Result<Vec<String>> {
        let mut updates: Vec<CommandUpdate> = Vec::new();
        for line in lines {
            self.batch += 1;
            updates.push(ready(&format!("p{peer}-{}", self.batch), parse_dsl_line(line)?));
        }
        let ids = updates.iter().map(|update| update.id.clone()).collect();
        self.act(peer, vec![PeerAction::commands(self.batch, updates)])?;
        Ok(ids)
    }

    fn run(&mut self, supervisor: &mut Supervisor, peer: usize, lines: &[&str]) -> Result<()> {
        let ids = self.send(peer, lines)?;
        let observed = self.peer(peer).clone();
        supervisor.wait_for(self.wait, &format!("peer {peer} command results"), |_, _| {
            let results: HashMap<_, _> = observed
                .observation()
                .received
                .iter()
                .filter_map(|event| match event {
                    ClientEvent::ComputerCommandResults { results, .. } => Some(results.clone()),
                    _ => None,
                })
                .flatten()
                .map(|result| (result.command_id.clone(), result))
                .collect();
            for id in &ids {
                match results.get(id) {
                    None => return Ok(None),
                    Some(result) => ensure!(result.ok, "peer {peer} command {id} failed: {:?}", result.error),
                }
            }
            Ok(Some(()))
        })
    }

    fn finish(&mut self, peer: usize) -> Result<()> {
        self.batch += 1;
        let update = ready(&format!("p{peer}-finish-{}", self.batch), CommandBody::empty(CommandKind::TaskFinish));
        self.act(peer, vec![PeerAction::commands(self.batch, vec![update])])
    }

    fn prompted(&self, supervisor: &mut Supervisor, peer: usize, instruction: &str, count: usize) -> Result<()> {
        let observed = self.peer(peer).clone();
        supervisor.wait_for(self.wait, &format!("peer {peer} prompt {count}"), |_, _| {
            let seen = observed.observation();
            let prompts = seen
                .received
                .iter()
                .filter(|event| matches!(event, ClientEvent::InputTextAppend { text, .. } if text == instruction));
            Ok((prompts.count() >= count).then_some(()))
        })
    }

    fn prompts(&self, peer: usize) -> usize {
        let seen = self.peer(peer).observation();
        seen.received.iter().filter(|event| matches!(event, ClientEvent::InputTextAppend { .. })).count()
    }

    fn screen(&self, supervisor: &mut Supervisor, peer: usize, text: &str) -> Result<()> {
        let expected = notes::band(text);
        let observed = self.peer(peer).clone();
        let mut last = None;
        supervisor
            .wait_for(self.wait, &format!("peer {peer} to see its own notes screen"), |_, _| {
                let seen = observed.observation();
                let Some(frame) = seen.video.last().and_then(|video| video.rgb.clone()) else { return Ok(None) };
                let seen = bands(&frame);
                last = seen;
                Ok(seen.is_some_and(|seen| same(&seen, &expected)).then_some(()))
            })
            .with_context(|| format!("expected band {expected:?}, last decoded {last:?}"))?;
        clean(peer, self.peer(peer))
    }

    fn shutdown(self) -> Result<()> {
        let wait = self.wait;
        let mocks = self.mocks;
        let done = self.runtime.block_on(async {
            timeout(wait, async {
                for (server, peer) in mocks {
                    peer.shutdown().await;
                    server.shutdown().await;
                }
            })
            .await
        });
        self.runtime.shutdown_timeout(wait);
        done.context("timed out shutting down the fork peers")
    }
}

fn clean(peer: usize, observed: &MockPeer) -> Result<()> {
    let seen = observed.observation();
    let errors: Vec<_> = seen.video.iter().flat_map(|video| &video.errors).collect();
    ensure!(seen.video.iter().all(|video| video.error_count == 0), "peer {peer} decoded {errors:?}");
    Ok(())
}

type Bands = [Rgb; notes::SEGMENTS];

fn segment_samples(segment: usize) -> impl Iterator<Item = (u32, u32)> {
    let width = (glyphs::WIDTH / notes::SEGMENTS) as u32;
    let (x0, x1) = (segment as u32 * width + BAND_INSET, (segment as u32 + 1) * width - BAND_INSET);
    (BAND_ROWS.0..BAND_ROWS.1).step_by(8).flat_map(move |y| (x0..x1).step_by(8).map(move |x| (x, y)))
}

fn bands(frame: &Frame) -> Option<Bands> {
    if frame.width as usize != glyphs::WIDTH || frame.height < BAND_ROWS.1 {
        return None;
    }
    Some(std::array::from_fn(|segment| {
        let (mut r, mut g, mut b, mut n) = (0u64, 0u64, 0u64, 0u64);
        for (x, y) in segment_samples(segment) {
            let pixel = frame.pixel(x, y);
            (r, g, b, n) = (r + u64::from(pixel.r), g + u64::from(pixel.g), b + u64::from(pixel.b), n + 1);
        }
        Rgb::new((r / n) as u8, (g / n) as u8, (b / n) as u8)
    }))
}

fn uniform_bands(frame: &Frame) -> Option<Bands> {
    let means = bands(frame)?;
    let uniform = means
        .iter()
        .enumerate()
        .all(|(segment, &mean)| segment_samples(segment).all(|(x, y)| close(frame.pixel(x, y), mean)));
    uniform.then_some(means)
}

fn same(a: &Bands, b: &Bands) -> bool {
    a.iter().zip(b).all(|(&a, &b)| close(a, b))
}

fn timelines() -> [(usize, String); 3] {
    [
        (COMPACT.peer, edited(&[COMPACT.text])),
        (COLUMNS.peer, edited(&[COLUMNS.text, SUMMARY])),
        (OUTLINE.peer, edited(&[OUTLINE_TYPED])),
    ]
}

fn states(peer: usize, own: bool) -> BTreeSet<String> {
    let prefixes = |text: &str| -> Vec<String> {
        (ORIGINAL.len()..=text.len()).filter(|&n| text.is_char_boundary(n)).map(|n| text[..n].to_owned()).collect()
    };
    let all = |own: bool| -> BTreeSet<String> {
        timelines().iter().filter(|(p, _)| (*p == peer) == own).flat_map(|(_, text)| prefixes(text)).collect()
    };
    let mine = all(true);
    if own { mine } else { all(false).difference(&mine).cloned().collect() }
}

fn distinct_timelines() -> Result<()> {
    for peer in [COMPACT.peer, COLUMNS.peer, OUTLINE.peer] {
        for theirs in states(peer, false) {
            let collision = states(peer, true).into_iter().find(|mine| same(&notes::band(mine), &notes::band(&theirs)));
            ensure!(collision.is_none(), "{theirs:?} and {collision:?} share a notes band, so pick other texts");
        }
    }
    Ok(())
}

fn own_screen<const PEER: usize>(frame: &Frame) -> Result<()> {
    let Some(seen) = uniform_bands(frame) else { return Ok(()) };
    let theirs = states(PEER, false).into_iter().find(|text| same(&seen, &notes::band(text)));
    ensure!(theirs.is_none(), "peer {PEER} decoded another branch's notes screen for {theirs:?}");
    Ok(())
}

fn close(a: Rgb, b: Rgb) -> bool {
    [(a.r, b.r), (a.g, b.g), (a.b, b.b)].iter().all(|&(x, y)| (i32::from(x) - i32::from(y)).abs() <= BAND_TOLERANCE)
}

struct Fork {
    name: String,
    pid: i32,
    input: Option<io::PipeWriter>,
    lines: Receiver<io::Result<String>>,
    events: Vec<Value>,
    token: String,
    wait: Duration,
    started: Instant,
    exiting: Option<ExpectedDaemon>,
}

impl Fork {
    fn start(
        supervisor: &mut Supervisor,
        lab: &Lab,
        peers: &Peers,
        name: &str,
        max: u16,
        extra: &[&str],
    ) -> Result<Self> {
        let (workspace, storage) = (lab.workspace.to_str().unwrap(), lab.storage.to_str().unwrap());
        let max = max.to_string();
        let url = peers.url(0);
        let mut args = vec!["fork", "--workspace", workspace, "--storage", storage, "--max-concurrent", &max];
        args.extend(["--ghost-size", "1280x720", "--launch", &lab.launch, "--no-ice-servers", "--no-discovery"]);
        args.extend(["--signaling-url", &url]);
        args.extend(extra);
        let started = Instant::now();
        let (pid, input, output) = supervisor.start_piped(
            name,
            lab.context.app_bin,
            &args,
            &[("OPENDYV_ACCESS_TOKEN", &peers.token), ("RUST_LOG", "info")],
        )?;
        let record = fs::File::create(supervisor.dir().join("logs").join(format!("{name}.events.jsonl")))?;
        let (tx, lines) = mpsc::sync_channel(256);
        std::thread::Builder::new().name(format!("{name}-stdout")).spawn(move || {
            let mut record = record;
            for line in BufReader::new(output).lines() {
                if let Ok(line) = &line {
                    let _ = writeln!(record, "{line}");
                }
                if tx.send(line).is_err() {
                    break;
                }
            }
        })?;
        Ok(Self {
            name: name.into(),
            pid,
            input: Some(input),
            lines,
            events: Vec::new(),
            token: peers.token.clone(),
            wait: lab.wait(),
            started,
            exiting: None,
        })
    }

    fn send(&mut self, command: Value) -> Result<usize> {
        let mark = self.events.len();
        writeln!(self.input.as_mut().context("fork input closed")?, "{command}")?;
        Ok(mark)
    }

    fn last(&mut self, supervisor: &mut Supervisor, command: Value) -> Result<usize> {
        self.exiting = Some(supervisor.expect_daemon_exit(self.pid)?);
        self.send(command)
    }

    fn branch(&mut self, peers: &Peers, peer: usize, name: &str, instruction: &str) -> Result<usize> {
        self.send(json!({"cmd":"branch","name":name,"instruction":instruction,"signaling_url":peers.url(peer)}))
    }

    fn pump(&mut self) -> Result<bool> {
        loop {
            match self.lines.try_recv() {
                Ok(line) => {
                    let line = line?;
                    ensure!(!line.contains(&self.token), "{} exposed the synthetic access token", self.name);
                    self.events.push(serde_json::from_str(&line).with_context(|| format!("invalid event {line}"))?);
                }
                Err(TryRecvError::Empty) => return Ok(true),
                Err(TryRecvError::Disconnected) => return Ok(false),
            }
        }
    }

    fn wait(
        &mut self,
        supervisor: &mut Supervisor,
        from: usize,
        what: &str,
        mut matches: impl FnMut(&Value) -> bool,
    ) -> Result<(usize, Value)> {
        let wait = self.wait;
        supervisor.wait_for(wait, what, |_, _| {
            let open = self.pump()?;
            if let Some(at) = self.events[from..].iter().position(&mut matches) {
                return Ok(Some((from + at, self.events[from + at].clone())));
            }
            ensure!(open, "{} closed its events before {what}", self.name);
            Ok(None)
        })
    }

    fn status(&mut self, supervisor: &mut Supervisor, from: usize, name: &str, status: &str) -> Result<(usize, Value)> {
        self.wait(supervisor, from, &format!("branch {name} {status}"), |v| {
            v["event"] == "branch" && v["name"] == name && v["status"] == status
        })
    }

    fn rejected(&mut self, supervisor: &mut Supervisor, command: Value, reason: &str) -> Result<()> {
        let mark = self.send(command.clone())?;
        let (_, event) = self.wait(supervisor, mark, &format!("{command} refused"), |v| v["event"] == "rejected")?;
        let message = event["message"].as_str().unwrap_or_default();
        ensure!(message.contains(reason), "{command} was refused with {message:?}, expected {reason:?}");
        Ok(())
    }

    fn close(mut self, supervisor: &mut Supervisor, reason: &str) -> Result<Duration> {
        let (_, closed) = self.wait(supervisor, 0, "the closed event", |v| v["event"] == "closed")?;
        ensure!(closed["reason"] == reason, "{} closed with {closed}, expected {reason}", self.name);
        drop(self.input.take());
        let until = deadline(self.wait)?;
        let child = match self.exiting.take() {
            Some(child) => child,
            None => supervisor.expect_daemon_exit(self.pid)?,
        };
        supervisor.finish_expected_daemon(child, until)?;
        let elapsed = self.started.elapsed();
        supervisor.wait_for(self.wait, "fork stdout EOF", |_, _| Ok((!self.pump()?).then_some(())))?;
        Ok(elapsed)
    }
}

fn refusal(supervisor: &mut Supervisor, lab: &Lab, outer: &mut Outer, missing: &str) -> Result<()> {
    let peers = Peers::start(1, lab.wait())?;
    let mut fork = Fork::start(supervisor, lab, &peers, "fork-refused", 1, &[])?;
    fork.branch(&peers, 0, "refused", "edit the plan")?;
    let (_, failed) = fork.status(supervisor, 0, "refused", "failed")?;
    let error = failed["error"].as_str().unwrap_or_default();
    ensure!(error.contains("ghost write confinement is unavailable"), "unexpected refusal: {error}");
    ensure!(peers.prompts(0) == 0, "a refused branch reached its peer");
    fork.last(supervisor, json!({"cmd":"discard"}))?;
    fork.close(supervisor, "discarded")?;
    peers.shutdown()?;
    lab.say(&format!("refusal: with {missing}, a branch failed closed ({error})"));
    outer.settled(supervisor, lab, "refusal")
}

struct Branch {
    peer: usize,
    name: &'static str,
    instruction: &'static str,
    text: &'static str,
}

const COMPACT: Branch =
    Branch { peer: 0, name: "compact", instruction: "Make the plan compact", text: "compact layout" };
const COLUMNS: Branch = Branch { peer: 1, name: "columns", instruction: "Split the plan in two", text: "two columns" };
const OUTLINE: Branch = Branch { peer: 2, name: "outline", instruction: "Outline the plan", text: "outline first" };
const SUMMARY: &str = "summary below";
const OUTLINE_TYPED: &str = "outline f";

fn edited(lines: &[&str]) -> String {
    std::iter::once(ORIGINAL).chain(lines.iter().copied()).collect::<Vec<_>>().join("\n")
}

fn type_line(supervisor: &mut Supervisor, peers: &mut Peers, peer: usize, text: &str, save: bool) -> Result<()> {
    let typed = format!("type {text}");
    let mut lines = vec!["press enter", typed.as_str()];
    if save {
        lines.push("hotkey ctrl+s");
    }
    peers.run(supervisor, peer, &lines)
}

fn completed(fork: &Fork, at: usize) -> &Value {
    &fork.events[at]
}

fn check_completed(
    supervisor: &mut Supervisor,
    lab: &Lab,
    event: &Value,
    text: &str,
    others: &[&str],
) -> Result<String> {
    let name = event["name"].as_str().unwrap_or_default();
    let changes = event["changes"].as_array().context("missing changes")?;
    ensure!(
        changes.len() == 1 && changes[0]["path"] == NOTES && changes[0]["kind"] == "modified",
        "{name}: expected one modified {NOTES}, got {changes:?}"
    );
    let diff = changes[0]["diff"].as_str().context("missing diff")?;
    for line in text.lines().skip(1) {
        ensure!(diff.contains(&format!("+{line}")), "{name}: the diff misses {line:?}: {diff}");
    }
    for other in others {
        ensure!(!diff.contains(other), "{name}: the diff shows another branch's edit {other:?}");
    }
    let preview = &event["preview"];
    ensure!(preview["width"] == 1280 && preview["height"] == 720, "{name}: unexpected preview {preview}");
    let expected = lab.preview(supervisor, text)?;
    ensure!(preview["rgba_sha256"] == expected, "{name}: the preview is not this branch's screen");
    ensure!(event["approved"] == false && event["review"].is_string(), "{name}: unexpected review state {event}");
    Ok(expected)
}

fn compare(supervisor: &mut Supervisor, lab: &Lab, outer: &mut Outer) -> Result<()> {
    distinct_timelines()?;
    let checks: [fn(&Frame) -> Result<()>; 3] = [own_screen::<0>, own_screen::<1>, own_screen::<2>];
    let mut peers = Peers::with(checks.into_iter().map(MockPeer::checking_frames).collect(), lab.wait())?;
    let mut fork = Fork::start(supervisor, lab, &peers, "fork-compare", 3, &[])?;
    for branch in [&COMPACT, &COLUMNS, &OUTLINE] {
        fork.branch(&peers, branch.peer, branch.name, branch.instruction)?;
    }
    let (_, checkpoint) = fork.wait(supervisor, 0, "the checkpoint", |v| v["event"] == "checkpoint")?;
    for file in checkpoint["files"].as_array().context("missing checkpoint files")? {
        let path = file["path"].as_str().context("missing path")?;
        let bytes = lab.original.get(path).cloned().flatten().with_context(|| format!("unknown file {path}"))?;
        ensure!(file["sha256"] == lab.sha256(supervisor, &bytes)?, "checkpoint hash differs for {path}");
    }
    ensure!(checkpoint["file_count"] == 3, "unexpected checkpoint {checkpoint}");
    let mut ids = HashMap::new();
    for branch in [&COMPACT, &COLUMNS, &OUTLINE] {
        let (_, running) = fork.status(supervisor, 0, branch.name, "running")?;
        ids.insert(branch.name, running["id"].as_str().context("missing id")?.to_owned());
        peers.prompted(supervisor, branch.peer, branch.instruction, 1)?;
    }
    ensure!(ids.values().collect::<HashSet<_>>().len() == 3, "branch ids repeat");
    let ghosts = lab.apps(supervisor, 3)?;
    let workspaces = lab.workspaces()?;
    ensure!(workspaces.len() == 3, "expected three branch workspaces, found {workspaces:?}");
    for workspace in &workspaces {
        ensure!(tree(workspace)? == lab.original, "{} did not start at the checkpoint", workspace.display());
    }
    lab.say("compare: three branches start from identical checkpoint bytes in their own workspaces");

    type_line(supervisor, &mut peers, COMPACT.peer, COMPACT.text, true)?;
    type_line(supervisor, &mut peers, COLUMNS.peer, COLUMNS.text, true)?;
    type_line(supervisor, &mut peers, OUTLINE.peer, OUTLINE_TYPED, false)?;
    let compact = edited(&[COMPACT.text]);
    let columns = edited(&[COLUMNS.text]);
    for (branch, text) in
        [(&COMPACT, compact.as_str()), (&COLUMNS, columns.as_str()), (&OUTLINE, edited(&[OUTLINE_TYPED]).as_str())]
    {
        peers.screen(supervisor, branch.peer, text)?;
    }
    let mut owners = HashMap::new();
    for ghost in &ghosts {
        let input = typed(&records(&ghost.join(APP_LOG))?);
        let owner = [&COMPACT, &COLUMNS, &OUTLINE]
            .into_iter()
            .find(|branch| input == format!("\n{}", if branch.name == "outline" { OUTLINE_TYPED } else { branch.text }))
            .with_context(|| format!("ghost {} received {input:?}", ghost.display()))?;
        ensure!(owners.insert(owner.name, ghost.clone()).is_none(), "two ghosts received {}'s input", owner.name);
    }
    let mut saved: Vec<_> = workspaces.iter().map(|w| fs::read_to_string(w.join(NOTES))).collect::<Result<_, _>>()?;
    saved.sort();
    let mut expected = vec![compact.clone(), columns.clone(), ORIGINAL.to_owned()];
    expected.sort();
    ensure!(saved == expected, "branch workspaces hold {saved:?}");
    lab.say(
        "compare: each ghost received only its own peer's keys, showed only its own screen and saved only its edit",
    );

    peers.finish(COLUMNS.peer)?;
    let (first, _) = fork.status(supervisor, 0, COLUMNS.name, "completed")?;
    peers.finish(COMPACT.peer)?;
    let (second, _) = fork.status(supervisor, 0, COMPACT.name, "completed")?;
    ensure!(first < second, "completion order");
    let columns_event = completed(&fork, first).clone();
    let compact_event = completed(&fork, second).clone();
    ensure!(columns_event["id"] == ids[COLUMNS.name] && compact_event["id"] == ids[COMPACT.name], "ids moved");
    let columns_sha = check_completed(supervisor, lab, &columns_event, &columns, &[COMPACT.text, "outline"])?;
    let compact_sha = check_completed(supervisor, lab, &compact_event, &compact, &[COLUMNS.text, "outline"])?;
    ensure!(columns_sha != compact_sha, "two branches share one preview");
    lab.say(&format!(
        "compare: {} finished before {}; each preview ({}.., {}..) and diff stayed on its own branch id",
        COLUMNS.name,
        COMPACT.name,
        &columns_sha[..12],
        &compact_sha[..12]
    ));

    let outline_ghost = owners[OUTLINE.name].clone();
    let mark = fork.send(json!({"cmd":"cancel","branch":OUTLINE.name}))?;
    fork.status(supervisor, mark, OUTLINE.name, "cancelled")?;
    supervisor.wait_for(lab.wait(), "the cancelled branch's ghost and workspace to go", |_, _| {
        Ok((!outline_ghost.exists() && lab.workspaces()?.len() == 2).then_some(()))
    })?;
    lab.say("compare: cancelling outline mid-edit removed its ghost and workspace");

    let review = columns_event["review"].clone();
    let mark = fork.send(json!({"cmd":"approve","branch":COLUMNS.name,"review":review}))?;
    fork.wait(supervisor, mark, "columns approved", |v| v["name"] == COLUMNS.name && v["approved"] == true)?;
    fork.rejected(supervisor, json!({"cmd":"approve","branch":COMPACT.name,"review":review}), "another branch")?;
    let destination = lab.base.join("kept");
    let keep =
        |branch: &str, review: &Value| json!({"cmd":"keep","branch":branch,"review":review,"destination":destination});
    fork.rejected(supervisor, keep(COMPACT.name, &review), "another branch")?;
    fork.rejected(supervisor, keep(COMPACT.name, &compact_event["review"]), "approve")?;
    lab.say("compare: approving columns gave compact no approval; its review and keep were refused");

    let mark = fork.send(json!({"cmd":"continue","branch":COLUMNS.name,"instruction":"Add a summary"}))?;
    fork.status(supervisor, mark, COLUMNS.name, "running")?;
    peers.prompted(supervisor, COLUMNS.peer, "Add a summary", 1)?;
    type_line(supervisor, &mut peers, COLUMNS.peer, SUMMARY, true)?;
    let corrected = edited(&[COLUMNS.text, SUMMARY]);
    peers.screen(supervisor, COLUMNS.peer, &corrected)?;
    peers.finish(COLUMNS.peer)?;
    let (at, _) = fork.status(supervisor, mark, COLUMNS.name, "completed")?;
    let fresh = completed(&fork, at).clone();
    ensure!(fresh["id"] == ids[COLUMNS.name] && fresh["review"] != review, "continuing kept the old review");
    check_completed(supervisor, lab, &fresh, &corrected, &[COMPACT.text])?;
    fork.rejected(supervisor, json!({"cmd":"approve","branch":COLUMNS.name,"review":review}), "stale")?;
    fork.rejected(supervisor, keep(COLUMNS.name, &review), "stale")?;
    fork.rejected(supervisor, keep(COLUMNS.name, &fresh["review"]), "approve")?;
    let mark = fork.send(json!({"cmd":"approve","branch":COLUMNS.name,"review":fresh["review"]}))?;
    fork.wait(supervisor, mark, "columns approved again", |v| v["name"] == COLUMNS.name && v["approved"] == true)?;
    lab.say("compare: continuing columns voided its approval; the old review was refused until a fresh one");

    let existing = lab.base.join("existing");
    fs::create_dir(&existing)?;
    fs::write(existing.join("keep.txt"), "untouched")?;
    let refused = |destination: &Path| json!({"cmd":"keep","branch":COLUMNS.name,"review":fresh["review"],"destination":destination});
    fork.rejected(supervisor, refused(&existing), "already exists")?;
    ensure!(tree(&existing)? == Tree::from([("keep.txt".into(), Some(b"untouched".to_vec()))]), "existing changed");
    let locked = lab.base.join("locked");
    fs::create_dir(&locked)?;
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500))?;
    let failed = fork.rejected(supervisor, refused(&locked.join("kept")), "");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700))?;
    failed?;
    ensure!(fs::read_dir(&locked)?.next().is_none(), "a failed export left files behind");
    lab.say("compare: keep refused an existing destination and left nothing behind when the export failed");

    let mark = fork.last(supervisor, keep(COLUMNS.name, &fresh["review"]))?;
    let (_, kept) = fork.wait(supervisor, mark, "the kept event", |v| v["event"] == "kept")?;
    ensure!(kept["id"] == ids[COLUMNS.name] && kept["name"] == COLUMNS.name, "kept the wrong branch: {kept}");
    fork.close(supervisor, "kept")?;
    let mut expected = lab.original.clone();
    expected.insert(NOTES.into(), Some(corrected.clone().into_bytes()));
    ensure!(tree(&destination)? == expected, "the export differs from the reviewed preview");
    let observed: Vec<_> = (0..3).map(|peer| peers.peer(peer).clone()).collect();
    peers.shutdown()?;
    for (peer, observed) in observed.iter().enumerate() {
        clean(peer, observed)?;
    }
    lab.say("compare: kept columns; the export matches its reviewed version byte for byte");
    outer.settled(supervisor, lab, "compare")
}

fn discard(supervisor: &mut Supervisor, lab: &Lab, outer: &mut Outer) -> Result<()> {
    let mut peers = Peers::start(4, lab.wait())?;
    let mut fork = Fork::start(supervisor, lab, &peers, "fork-discard", 1, &[])?;
    let names = ["finished", "failing", "running", "queued"];
    for (peer, name) in names.into_iter().enumerate() {
        fork.branch(&peers, peer, name, &format!("Try {name}"))?;
    }
    fork.status(supervisor, 0, "finished", "running")?;
    peers.prompted(supervisor, 0, "Try finished", 1)?;
    lab.apps(supervisor, 1)?;
    type_line(supervisor, &mut peers, 0, "draft a", true)?;
    peers.finish(0)?;
    let (mark, _) = fork.status(supervisor, 0, "finished", "completed")?;
    fork.status(supervisor, mark, "failing", "running")?;
    peers.prompted(supervisor, 1, "Try failing", 1)?;
    peers.act(1, vec![PeerAction::session_closed(CloseReason::ServerClosed, "lab failure")])?;
    let (mark, failed) = fork.status(supervisor, mark, "failing", "failed")?;
    ensure!(failed["error"].as_str().is_some_and(|e| !e.is_empty()), "missing failure reason");
    fork.status(supervisor, mark, "running", "running")?;
    peers.prompted(supervisor, 2, "Try running", 1)?;
    lab.apps(supervisor, 2)?;
    let mark = fork.send(json!({"cmd":"status"}))?;
    fork.status(supervisor, mark, "queued", "queued")?;
    ensure!(peers.prompts(3) == 0, "the queued branch reached its peer");
    lab.unchanged()?;
    let before: Vec<_> = fs::read_dir(&lab.base)?.map(|e| e.map(|e| e.file_name())).collect::<Result<_, _>>()?;
    fork.last(supervisor, json!({"cmd":"discard"}))?;
    fork.close(supervisor, "discarded")?;
    let after: Vec<_> = fs::read_dir(&lab.base)?.map(|e| e.map(|e| e.file_name())).collect::<Result<_, _>>()?;
    ensure!(before == after, "discard exported something");
    ensure!(peers.prompts(3) == 0, "the queued branch started during discard");
    peers.shutdown()?;
    lab.say("discard: one completed, one failed, one running and one queued branch discarded with nothing exported");
    outer.settled(supervisor, lab, "discard")
}

fn stop(supervisor: &mut Supervisor, lab: &Lab, outer: &mut Outer) -> Result<()> {
    let mut peers = Peers::start(3, lab.wait())?;
    let mut fork = Fork::start(supervisor, lab, &peers, "fork-stop", 1, &[])?;
    for (peer, name) in ["holding", "second", "third"].into_iter().enumerate() {
        fork.branch(&peers, peer, name, &format!("Do {name}"))?;
    }
    fork.status(supervisor, 0, "holding", "running")?;
    fork.status(supervisor, 0, "third", "queued")?;
    peers.prompted(supervisor, 0, "Do holding", 1)?;
    let ghost = lab.apps(supervisor, 1)?.remove(0);
    let mut log = fs::File::open(ghost.join(APP_LOG))?;
    peers.run(supervisor, 0, &["hold shift", "hold left"])?;
    let mut seen = String::new();
    supervisor.wait_for(lab.wait(), "held shift and left button in the ghost", |_, _| {
        log.read_to_string(&mut seen)?;
        let events = parse(&seen)?;
        Ok((events.iter().any(|e| shift(e, true)) && events.iter().any(|e| left(e, true))).then_some(()))
    })?;
    fork.last(supervisor, json!({"cmd":"stop"}))?;
    fork.close(supervisor, "stopped")?;
    log.read_to_string(&mut seen)?;
    let events = parse(&seen)?;
    ensure!(events.iter().any(|e| shift(e, false)), "stop left shift held: {events:?}");
    ensure!(events.iter().any(|e| left(e, false)), "stop left the left button held: {events:?}");
    ensure!(peers.prompts(1) == 0 && peers.prompts(2) == 0, "a queued branch started after stop");
    peers.shutdown()?;
    lab.say("stop: held shift and left button were released; the running and two queued branches were cleaned up");
    outer.settled(supervisor, lab, "stop")
}

fn parse(text: &str) -> Result<Vec<Event>> {
    text.lines().filter(|line| !line.is_empty()).map(|line| Ok(Record::parse_line(line)?.event)).collect()
}

fn shift(event: &Event, down: bool) -> bool {
    matches!(event, Event::Key { code, pressed, .. } if code == "ShiftLeft" && *pressed == down)
}

fn left(event: &Event, down: bool) -> bool {
    matches!(event, Event::Button { button: Button::Left, pressed, .. } if *pressed == down)
}

fn crash(supervisor: &mut Supervisor, lab: &Lab, outer: &mut Outer) -> Result<()> {
    let mut peers = Peers::start(3, lab.wait())?;
    let mut fork = Fork::start(supervisor, lab, &peers, "fork-crash", 2, &[])?;
    for (peer, name) in ["left", "right"].into_iter().enumerate() {
        fork.branch(&peers, peer, name, &format!("Edit {name}"))?;
        fork.status(supervisor, 0, name, "running")?;
        peers.prompted(supervisor, peer, &format!("Edit {name}"), 1)?;
    }
    let stale = lab.apps(supervisor, 2)?;
    type_line(supervisor, &mut peers, 0, "before crash", true)?;
    supervisor.kill_daemon(fork.pid, deadline(lab.wait())?)?;
    ensure!(lab.ghost_dirs()?.len() == 2 && lab.workspaces()?.len() == 2, "SIGKILL left no stale ghosts or workspaces");
    lab.unchanged()?;
    lab.say("crash: SIGKILL left two ghosts and two branch workspaces behind");

    let mut fork = Fork::start(supervisor, lab, &peers, "fork-restart", 1, &["--dry-run"])?;
    fork.branch(&peers, 2, "dry", "Look only")?;
    fork.status(supervisor, 0, "dry", "running")?;
    let ghost = supervisor.wait_for(lab.wait(), "a fresh ghost after the restart", |_, _| {
        let ghosts = lab.ghost_dirs()?;
        Ok((ghosts.len() == 1 && !stale.contains(&ghosts[0]) && lab.workspaces()?.len() == 1)
            .then(|| ghosts[0].clone()))
    })?;
    lab.say("crash: the restart reaped the stale ghosts and swept their workspaces");
    let listener = UnixListener::bind(ghost.join("eis")).context("dry-run created a ghost EIS socket")?;
    listener.set_nonblocking(true)?;
    peers.prompted(supervisor, 2, "Look only", 1)?;
    lab.apps(supervisor, 1)?;
    type_line(supervisor, &mut peers, 2, "dry run", true)?;
    peers.finish(2)?;
    let (_, done) = fork.status(supervisor, 0, "dry", "completed")?;
    ensure!(done["changes"].as_array().is_some_and(Vec::is_empty), "dry-run changed the branch: {done}");
    ensure!(
        matches!(listener.accept(), Err(err) if err.kind() == ErrorKind::WouldBlock),
        "dry-run connected to the ghost EIS"
    );
    let input = records(&ghost.join(APP_LOG))?;
    ensure!(
        input.iter().all(|r| matches!(r.event, Event::Presented { .. } | Event::Modifiers(_))),
        "dry-run delivered input: {input:?}"
    );
    fork.last(supervisor, json!({"cmd":"discard"}))?;
    fork.close(supervisor, "discarded")?;
    drop(listener);
    peers.shutdown()?;
    lab.say("crash: the --dry-run restart made zero EIS connections and delivered zero input events");
    outer.settled(supervisor, lab, "crash")
}

struct Sampler {
    stop: Arc<AtomicBool>,
    peak: Arc<Mutex<u64>>,
    thread: std::thread::JoinHandle<()>,
}

impl Sampler {
    fn start(root: i32) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let peak = Arc::new(Mutex::new(0));
        let (flag, max) = (stop.clone(), peak.clone());
        let thread = std::thread::Builder::new().name("fork-rss".into()).spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                let rss = tree_rss(root);
                let mut max = max.lock().unwrap();
                *max = (*max).max(rss);
                drop(max);
                std::thread::sleep(Duration::from_millis(50));
            }
        })?;
        Ok(Self { stop, peak, thread })
    }

    fn finish(self) -> u64 {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.join();
        *self.peak.lock().unwrap()
    }
}

fn tree_rss(root: i32) -> u64 {
    let mut parents: HashMap<i32, Vec<i32>> = HashMap::new();
    for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else { continue };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else { continue };
        let Some(ppid) = stat.rsplit(')').next().and_then(|rest| rest.split_whitespace().nth(1)) else { continue };
        if let Ok(ppid) = ppid.parse() {
            parents.entry(ppid).or_default().push(pid);
        }
    }
    let (mut stack, mut total) = (vec![root], 0);
    while let Some(pid) = stack.pop() {
        if let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) {
            total += status
                .lines()
                .find_map(|line| line.strip_prefix("VmRSS:"))
                .and_then(|value| value.split_whitespace().next()?.parse::<u64>().ok())
                .unwrap_or(0);
        }
        stack.extend(parents.get(&pid).into_iter().flatten());
    }
    total
}

struct Timing {
    setup: Duration,
    edit: Duration,
    review: Duration,
    correction: Duration,
    wall: Duration,
    peak_kib: u64,
}

fn mib(kib: u64) -> f64 {
    kib as f64 / 1024.0
}

fn measure(supervisor: &mut Supervisor, lab: &Lab, outer: &mut Outer) -> Result<()> {
    let one = fork_timing(supervisor, lab, 1)?;
    outer.settled(supervisor, lab, "measure 1 branch")?;
    let three = fork_timing(supervisor, lab, 3)?;
    outer.settled(supervisor, lab, "measure 3 branches")?;
    let manual = manual_timing(supervisor, lab)?;
    outer.settled(supervisor, lab, "measure manual")?;
    for (label, t) in [("fork, 1 branch", &one), ("fork, 3 branches", &three), ("manual, 3 copies", &manual)] {
        lab.say(&format!(
            "measure {label}: wall {:.1} s, peak RSS {:.0} MiB; setup {:.2} s, edit {:.2} s, review {:.2} s, \
             correction {:.2} s",
            t.wall.as_secs_f64(),
            mib(t.peak_kib),
            t.setup.as_secs_f64(),
            t.edit.as_secs_f64(),
            t.review.as_secs_f64(),
            t.correction.as_secs_f64()
        ));
    }
    Ok(())
}

const TEXTS: [&str; 3] = ["first idea", "second idea", "third idea"];

fn fork_timing(supervisor: &mut Supervisor, lab: &Lab, count: usize) -> Result<Timing> {
    let mut peers = Peers::start(count, lab.wait())?;
    let mut fork = Fork::start(supervisor, lab, &peers, &format!("fork-measure-{count}"), count as u16, &[])?;
    let sampler = Sampler::start(fork.pid)?;
    let started = fork.started;
    for (peer, text) in TEXTS.iter().enumerate().take(count) {
        fork.branch(&peers, peer, text, &format!("Write the {text}"))?;
    }
    for (peer, text) in TEXTS.iter().enumerate().take(count) {
        fork.status(supervisor, 0, text, "running")?;
        peers.prompted(supervisor, peer, &format!("Write the {text}"), 1)?;
    }
    lab.apps(supervisor, count)?;
    let setup = started.elapsed();
    let editing = Instant::now();
    for (peer, text) in TEXTS.iter().enumerate().take(count) {
        type_line(supervisor, &mut peers, peer, text, true)?;
        peers.finish(peer)?;
    }
    let mut reviews = Vec::new();
    for text in TEXTS.iter().take(count) {
        let (_, done) = fork.status(supervisor, 0, text, "completed")?;
        reviews.push(done["review"].clone());
    }
    let edit = editing.elapsed();
    let reviewing = Instant::now();
    let mark = fork.send(json!({"cmd":"approve","branch":TEXTS[0],"review":reviews[0]}))?;
    fork.wait(supervisor, mark, "the first approval", |v| v["approved"] == true)?;
    let review = reviewing.elapsed();
    let correcting = Instant::now();
    let mark = fork.send(json!({"cmd":"continue","branch":TEXTS[0],"instruction":"Fix it"}))?;
    fork.status(supervisor, mark, TEXTS[0], "running")?;
    peers.prompted(supervisor, 0, "Fix it", 1)?;
    type_line(supervisor, &mut peers, 0, "fixed", true)?;
    peers.finish(0)?;
    let (at, _) = fork.status(supervisor, mark, TEXTS[0], "completed")?;
    let fresh = fork.events[at]["review"].clone();
    let mark = fork.send(json!({"cmd":"approve","branch":TEXTS[0],"review":fresh}))?;
    fork.wait(supervisor, mark, "the corrected approval", |v| v["approved"] == true)?;
    let correction = correcting.elapsed();
    let destination = lab.base.join(format!("measure-{count}"));
    fork.last(supervisor, json!({"cmd":"keep","branch":TEXTS[0],"review":fresh,"destination":destination}))?;
    let wall = fork.close(supervisor, "kept")?;
    let peak_kib = sampler.finish();
    ensure!(
        fs::read_to_string(destination.join(NOTES))? == edited(&[TEXTS[0], "fixed"]),
        "the measured export is wrong"
    );
    peers.shutdown()?;
    Ok(Timing { setup, edit, review, correction, wall, peak_kib })
}

fn manual_timing(supervisor: &mut Supervisor, lab: &Lab) -> Result<Timing> {
    let started = Instant::now();
    let copies: Vec<_> = (0..3).map(|i| lab.base.join(format!("manual-{i}"))).collect();
    for copy in &copies {
        let output = supervisor.run(
            "cp",
            [OsStr::new("-a"), lab.workspace.as_os_str(), copy.as_os_str()],
            deadline(lab.wait())?,
        )?;
        ensure!(output.success() && tree(copy)? == lab.original, "cannot copy the workspace");
    }
    let setup = started.elapsed();
    let mut peers = Peers::start(1, lab.wait())?;
    let mut peak_kib = 0;
    let editing = Instant::now();
    for (i, copy) in copies.iter().enumerate() {
        peak_kib = peak_kib.max(manual_edit(supervisor, lab, &mut peers, copy, &format!("manual-{i}"), TEXTS[i])?);
    }
    let edit = editing.elapsed();
    let reviewing = Instant::now();
    for copy in &copies {
        let output = supervisor.try_run(
            "diff",
            [OsStr::new("-ru"), lab.workspace.as_os_str(), copy.as_os_str()],
            deadline(lab.wait())?,
        )?;
        ensure!(output.stdout_text().contains("+"), "manual review found no change in {}", copy.display());
    }
    let review = reviewing.elapsed();
    let correcting = Instant::now();
    peak_kib = peak_kib.max(manual_edit(supervisor, lab, &mut peers, &copies[0], "manual-fix", "fixed")?);
    let output = supervisor.try_run(
        "diff",
        [OsStr::new("-ru"), lab.workspace.as_os_str(), copies[0].as_os_str()],
        deadline(lab.wait())?,
    )?;
    ensure!(output.stdout_text().contains("+fixed"), "manual correction missing");
    let correction = correcting.elapsed();
    let wall = started.elapsed();
    ensure!(fs::read_to_string(copies[0].join(NOTES))? == edited(&[TEXTS[0], "fixed"]), "manual copy is wrong");
    peers.shutdown()?;
    for copy in &copies {
        fs::remove_dir_all(copy)?;
    }
    Ok(Timing { setup, edit, review, correction, wall, peak_kib })
}

fn manual_edit(
    supervisor: &mut Supervisor,
    lab: &Lab,
    peers: &mut Peers,
    copy: &Path,
    name: &str,
    text: &str,
) -> Result<u64> {
    let log = supervisor.dir().join(format!("{name}.jsonl"));
    let lab_bin = lab.context.lab_bin.to_str().context("invalid lab path")?;
    let notes = copy.join(NOTES);
    let launch = shlex::try_join([
        lab_bin,
        "--backend",
        "wayland",
        "--notes",
        notes.to_str().context("invalid notes path")?,
        "--log",
        log.to_str().context("invalid log path")?,
    ])?;
    let url = peers.url(0);
    let prompt = format!("Write the {name} copy");
    let args = [
        "run",
        &prompt,
        "--ghost",
        "--ghost-size",
        "1280x720",
        "--launch",
        &launch,
        "--no-audio",
        "--no-ice-servers",
        "--no-discovery",
        "--signaling-url",
        &url,
    ];
    let token = peers.token.clone();
    let pid = supervisor.start_with(name, lab.context.app_bin, args, &[("OPENDYV_ACCESS_TOKEN", &token)], None)?;
    let sampler = Sampler::start(pid)?;
    peers.prompted(supervisor, 0, &prompt, 1)?;
    let mut tail = LogTail::new(&log);
    tail.wait(supervisor, lab.wait(), "the manual notes window", |e| matches!(e, Event::Presented { .. }))?;
    type_line(supervisor, peers, 0, text, true)?;
    let child = supervisor.expect_daemon_exit(pid)?;
    let until = deadline(lab.wait())?;
    peers.send(0, &["stop"])?;
    supervisor.finish_expected_daemon(child, until)?;
    Ok(sampler.finish())
}
