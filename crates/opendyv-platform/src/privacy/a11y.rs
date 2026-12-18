use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{PrivacyPolicy, SecretPatterns};
use crate::window_tracking::{ProtectedSet, WindowId, WindowRect, WindowSnapshot};

pub(super) const MAX_NODES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("AT-SPI2 detection unavailable")]
pub struct ProbeError;

pub fn at_spi_available() -> bool {
    Probe::default().available()
}

pub fn is_focused_node_password() -> Result<bool, ProbeError> {
    Probe::default().read(Query { focus: true, ..Query::default() })?.is_focused_node_password()
}

#[derive(Default, Clone, PartialEq, Eq)]
pub(crate) struct Query {
    capability_only: bool,
    focus: bool,
    target: Option<(WindowId, u32)>,
    masks: bool,
    secrets: Option<SecretPatterns>,
    blocked: BTreeSet<u32>,
    origins: Option<BTreeMap<u32, Vec<(i32, i32)>>>,
    siblings: Vec<WindowRect>,
}

impl Query {
    pub(crate) fn windows_with_origins(
        policy: &PrivacyPolicy,
        focus: bool,
        set: &ProtectedSet,
        snapshot: Option<&WindowSnapshot>,
        limit: Duration,
        wayland_origins: bool,
        overlay: Option<WindowId>,
    ) -> Result<Self, ProbeError> {
        let mut query = Self { focus, ..Self::for_policy(policy, wayland_origins) };
        query.block(set)?;
        if query.origins.is_some() || focus || !query.blocked.is_empty() {
            let snapshot = snapshot.ok_or(ProbeError)?;
            snapshot.check_fresh(Instant::now(), limit).map_err(|_| ProbeError)?;
            if focus {
                let focused = snapshot.focused().map_err(|_| ProbeError)?.filter(|w| w.is_shown()).ok_or(ProbeError)?;
                let pid = focused.pid.filter(|&pid| pid != 0 && !query.blocked.contains(&pid)).ok_or(ProbeError)?;
                query.target = Some((focused.id, pid));
            }
            query.positions(snapshot, set, overlay);
        }
        Ok(query)
    }

    fn for_policy(policy: &PrivacyPolicy, wayland_origins: bool) -> Self {
        Self {
            masks: policy.shields.mask_password_fields,
            secrets: policy.shields.redact_secret_patterns.then(|| policy.secret_patterns.clone()),
            origins: (policy.accessibility_source().is_some() && wayland_origins).then(BTreeMap::new),
            ..Self::default()
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn capture(
        policy: &PrivacyPolicy,
        current: &ProtectedSet,
        recent: &[Arc<WindowSnapshot>],
        captured: &ProtectedSet,
        bracket: &[Arc<WindowSnapshot>],
    ) -> Result<Self, ProbeError> {
        Self::capture_with_origins(policy, current, recent, captured, bracket, needs_origins(), None)
    }

    pub(super) fn capture_with_origins(
        policy: &PrivacyPolicy,
        current: &ProtectedSet,
        recent: &[Arc<WindowSnapshot>],
        captured: &ProtectedSet,
        bracket: &[Arc<WindowSnapshot>],
        wayland_origins: bool,
        overlay: Option<WindowId>,
    ) -> Result<Self, ProbeError> {
        let mut query = Self::for_policy(policy, wayland_origins);
        query.block(current)?;
        query.block(captured)?;
        for snapshot in recent.iter().chain(bracket) {
            query.positions(snapshot, captured, overlay);
        }
        Ok(query)
    }

    fn block(&mut self, set: &ProtectedSet) -> Result<(), ProbeError> {
        for pid in set.protected_processes() {
            self.blocked.insert(pid.filter(|&pid| pid != 0).ok_or(ProbeError)?);
        }
        Ok(())
    }

    fn positions(&mut self, snapshot: &WindowSnapshot, set: &ProtectedSet, overlay: Option<WindowId>) {
        for window in snapshot.windows().iter().filter(|w| w.is_shown() && overlay != Some(w.id)) {
            let Some(pid) = window.pid else { continue };
            if self.blocked.contains(&pid) {
                if set.window(window.id).is_none() && !self.siblings.contains(&window.bounds) {
                    self.siblings.push(window.bounds);
                }
            } else if let Some(origins) = &mut self.origins {
                let origin = window.client_origin.unwrap_or((window.bounds.x, window.bounds.y));
                let positions = origins.entry(pid).or_default();
                if !positions.contains(&origin) {
                    positions.push(origin);
                }
            }
        }
    }
}

pub(super) fn needs_origins() -> bool {
    matches!(crate::detect_display_server(), crate::DisplayServer::Wayland)
}

pub(crate) type Redaction = (WindowRect, &'static str);

#[derive(Default, Clone)]
pub(crate) struct Reading {
    pub(crate) rects: Vec<Redaction>,
    pub(crate) focused: Option<bool>,
}

impl Reading {
    pub(crate) fn is_focused_node_password(&self) -> Result<bool, ProbeError> {
        self.focused.ok_or(ProbeError)
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Default)]
enum BusTarget {
    #[default]
    HostSession,
    /// Bound exclusively to an isolated session bus (such as a ghost desktop's private D-Bus).
    /// `None` fails closed without ever reading `$DBUS_SESSION_BUS_ADDRESS`.
    Isolated(Option<String>),
}

#[derive(Default)]
pub(crate) struct Probe {
    #[cfg(target_os = "linux")]
    bus: BusTarget,
    #[cfg(target_os = "linux")]
    worker: std::sync::OnceLock<Option<linux::Worker>>,
    #[cfg(test)]
    pub(crate) fixture: std::sync::Mutex<std::collections::VecDeque<Result<Reading, ProbeError>>>,
}

impl Probe {
    pub(crate) fn isolated(dbus_address: Option<String>) -> Self {
        #[cfg(target_os = "linux")]
        {
            Self { bus: BusTarget::Isolated(dbus_address), ..Self::default() }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = dbus_address;
            Self::default()
        }
    }

    pub(super) fn available(&self) -> bool {
        self.read(Query { capability_only: true, ..Query::default() }).is_ok()
    }

    pub(super) fn read(&self, query: Query) -> Result<Reading, ProbeError> {
        #[cfg(test)]
        {
            let mut fixture = self.fixture.lock().unwrap();
            if fixture.len() > 1 {
                return fixture.pop_front().unwrap();
            }
            if let Some(reading) = fixture.front() {
                return reading.clone();
            }
        }
        #[cfg(target_os = "linux")]
        {
            self.worker.get_or_init(|| linux::Worker::start(self.bus.clone())).as_ref().ok_or(ProbeError)?.read(query)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = query;
            Err(ProbeError)
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use dbus::blocking::{Connection, stdintf::org_freedesktop_dbus::Properties};
    use dbus::{Path, strings::BusName};
    use std::sync::mpsc;

    use super::*;

    use crate::privacy::secrets::{Matches, Scan};

    const TEXT: &str = "org.a11y.atspi.Text";
    const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
    const BUS: &str = "org.a11y.Bus";
    const REGISTRY: &str = "org.a11y.atspi.Registry";
    const ROOT: &str = "/org/a11y/atspi/accessible/root";
    const ROLE_PASSWORD_TEXT: u32 = 40;
    const ROLE_UNKNOWN: u32 = 67;
    const INVALID: u32 = 1;
    const DEFUNCT: u32 = 1 << 6;
    const FOCUSED: u32 = 1 << 12;
    const SHOWING: u32 = 1 << 25;
    const VISIBLE: u32 = 1 << 30;

    const BUDGET: Duration = Duration::from_millis(240);
    const CALL: Duration = Duration::from_millis(80);

    type Node = (String, Path<'static>);
    type Extents = (i32, i32, i32, i32);

    struct Request {
        query: Query,
        deadline: Instant,
        reply: mpsc::Sender<Result<Reading, ProbeError>>,
    }

    pub(super) struct Worker(mpsc::SyncSender<Request>);

    impl Worker {
        pub(super) fn start(bus: BusTarget) -> Option<Self> {
            let (tx, rx) = mpsc::sync_channel::<Request>(1);
            std::thread::Builder::new()
                .name("at-spi".into())
                .spawn(move || {
                    for request in rx {
                        let result = Tree::connect(&bus, request.deadline).and_then(|tree| tree.scan(request.query));
                        let _ = request.reply.send(result);
                    }
                })
                .ok()?;
            Some(Self(tx))
        }

        pub(super) fn read(&self, query: Query) -> Result<Reading, ProbeError> {
            let (reply, rx) = mpsc::channel();
            let deadline = Instant::now() + BUDGET;
            self.0.try_send(Request { query, deadline, reply }).map_err(|_| ProbeError)?;
            let reading =
                rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).map_err(|_| ProbeError)??;
            timeout(deadline)?;
            Ok(reading)
        }
    }

    fn timeout(deadline: Instant) -> Result<Duration, ProbeError> {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|d| d.as_millis() > 0)
            .map(|d| d.min(CALL))
            .ok_or(ProbeError)
    }

    impl From<dbus::Error> for ProbeError {
        fn from(_: dbus::Error) -> Self {
            Self
        }
    }

    struct Tree {
        bus: Connection,
        deadline: Instant,
    }

    impl Tree {
        fn connect(target: &BusTarget, deadline: Instant) -> Result<Self, ProbeError> {
            timeout(deadline)?;
            let session = match target {
                BusTarget::HostSession => Connection::new_session()?,
                BusTarget::Isolated(Some(address)) => {
                    if !address.starts_with("unix:") || address.contains(';') || address.contains('\0') {
                        return Err(ProbeError);
                    }
                    Connection::new_address(address)?
                }
                BusTarget::Isolated(None) => return Err(ProbeError),
            };
            let proxy = session.with_proxy(BUS, "/org/a11y/bus", timeout(deadline)?);
            if !proxy.get::<bool>("org.a11y.Status", "IsEnabled")? {
                return Err(ProbeError);
            }
            let (address,): (String,) = proxy.method_call(BUS, "GetAddress", ())?;
            if !address.starts_with("unix:") || address.contains(';') || address.contains('\0') {
                return Err(ProbeError);
            }
            Ok(Self { bus: Connection::new_address(&address)?, deadline })
        }

        fn call<R: dbus::arg::ReadAll>(&self, node: &Node, method: &str) -> Result<R, ProbeError> {
            let name = BusName::new(node.0.as_str()).map_err(|_| ProbeError)?;
            Ok(self.bus.with_proxy(name, &node.1, timeout(self.deadline)?).method_call(ACCESSIBLE, method, ())?)
        }

        fn pid(&self, name: &str) -> Result<u32, ProbeError> {
            if !name.starts_with(':') || name.contains('\0') {
                return Err(ProbeError);
            }
            let proxy = self.bus.with_proxy("org.freedesktop.DBus", "/org/freedesktop/DBus", timeout(self.deadline)?);
            let (pid,): (u32,) = proxy.method_call("org.freedesktop.DBus", "GetConnectionUnixProcessID", (name,))?;
            Ok(pid)
        }

        fn scan(&self, mut query: Query) -> Result<Reading, ProbeError> {
            let (roots,): (Vec<Node>,) = self.call(&(REGISTRY.into(), ROOT.into()), "GetChildren")?;
            if query.capability_only {
                return Ok(Reading::default());
            }
            let mut scanner = query.secrets.as_ref().map(Scan::new);
            let label = if query.masks { "Password" } else { "Secret" };
            let mut reading =
                Reading { rects: query.siblings.drain(..).map(|rect| (rect, label)).collect(), focused: None };
            self.walk(roots, &query, |node, pid, state| {
                let focused =
                    query.focus && query.target.is_none_or(|(_, target)| target == pid) && state & FOCUSED != 0;
                if !focused && !query.masks && scanner.is_none() {
                    return Ok(());
                }
                let (role,): (u32,) = self.call(node, "GetRole")?;
                if role == 0
                    || (focused
                        && (role == ROLE_UNKNOWN || reading.focused.replace(role == ROLE_PASSWORD_TEXT).is_some()))
                {
                    return Err(ProbeError);
                }
                let mode = u32::from(query.origins.is_some());
                let mut add = |bounds, label| {
                    let origins = match &query.origins {
                        Some(map) => map.get(&pid).ok_or(ProbeError)?.as_slice(),
                        None => &[(0, 0)],
                    };
                    for &origin in origins {
                        if reading.rects.len() >= MAX_NODES {
                            return Err(ProbeError);
                        }
                        reading.rects.push((padded(bounds, origin)?, label));
                    }
                    Ok(())
                };
                if role == ROLE_PASSWORD_TEXT {
                    if query.masks {
                        add(self.component(node, mode)?, "Password")?;
                    }
                } else if let Some(scanner) = &mut scanner {
                    self.scan_text(node, mode, scanner, |bounds| add(bounds, "Secret"))?;
                }
                Ok(())
            })?;
            Ok(reading)
        }

        fn component(&self, node: &Node, mode: u32) -> Result<Extents, ProbeError> {
            let proxy = self.bus.with_proxy(&node.0, &node.1, timeout(self.deadline)?);
            let (bounds,): (Extents,) = proxy.method_call("org.a11y.atspi.Component", "GetExtents", (mode,))?;
            Ok(bounds)
        }

        fn scan_text(
            &self,
            node: &Node,
            mode: u32,
            scanner: &mut Scan<'_>,
            mut add: impl FnMut(Extents) -> Result<(), ProbeError>,
        ) -> Result<(), ProbeError> {
            let (interfaces,): (Vec<String>,) = self.call(node, "GetInterfaces")?;
            if !interfaces.iter().any(|name| name == TEXT) {
                return Ok(());
            }
            let proxy = || Ok::<_, ProbeError>(self.bus.with_proxy(&node.0, &node.1, timeout(self.deadline)?));
            let count = proxy()?.get::<i32>(TEXT, "CharacterCount")?;
            let matches = scanner.matches(count, || {
                let (text,): (String,) = proxy()?.method_call(TEXT, "GetText", (0i32, count))?;
                Ok(text)
            })?;
            let Matches::Ranges(ranges) = matches else {
                return add(self.component(node, mode)?);
            };
            for range in ranges {
                let bounds: Result<Extents, _> =
                    proxy()?.method_call(TEXT, "GetRangeExtents", (range.start, range.end, mode));
                if let Ok(bounds) = bounds
                    && padded(bounds, (0, 0)).is_ok()
                {
                    add(bounds)?;
                } else {
                    return add(self.component(node, mode)?);
                }
            }
            Ok(())
        }

        fn walk(
            &self,
            mut pending: Vec<Node>,
            query: &Query,
            mut visit: impl FnMut(&Node, u32, u32) -> Result<(), ProbeError>,
        ) -> Result<(), ProbeError> {
            if pending.len() > MAX_NODES {
                return Err(ProbeError);
            }
            let mut owners = BTreeMap::new();
            let mut remaining = MAX_NODES;
            while let Some(node) = pending.pop() {
                remaining = remaining.checked_sub(1).ok_or(ProbeError)?;
                let pid = match owners.get(&node.0) {
                    Some(&pid) => pid,
                    None => {
                        let pid = self.pid(&node.0)?;
                        owners.insert(node.0.clone(), pid);
                        pid
                    }
                };
                if query.blocked.contains(&pid)
                    || (!query.masks
                        && query.secrets.is_none()
                        && query.target.is_some_and(|(_, target)| target != pid))
                {
                    continue;
                }
                let (states,): (Vec<u32>,) = self.call(&node, "GetState")?;
                let state = *states.first().ok_or(ProbeError)?;
                if state & (INVALID | DEFUNCT) != 0 {
                    return Err(ProbeError);
                }
                if state & (SHOWING | VISIBLE) == SHOWING | VISIBLE {
                    visit(&node, pid, state)?;
                } else if query.focus && query.target.is_none_or(|(_, target)| target == pid) && state & FOCUSED != 0 {
                    return Err(ProbeError);
                }
                let (children,): (Vec<Node>,) = self.call(&node, "GetChildren")?;
                if children.len() + pending.len() > remaining {
                    return Err(ProbeError);
                }
                pending.extend(children);
            }
            Ok(())
        }
    }

    fn padded((x, y, w, h): Extents, (ox, oy): (i32, i32)) -> Result<WindowRect, ProbeError> {
        const PAD: i32 = 8;
        if w <= 0 || h <= 0 || x == i32::MIN || y == i32::MIN {
            return Err(ProbeError);
        }
        let start =
            |offset: i32, origin: i32| offset.checked_add(origin).and_then(|v| v.checked_sub(PAD)).ok_or(ProbeError);
        Ok(WindowRect::new(start(x, ox)?, start(y, oy)?, w as u32 + 2 * PAD as u32, h as u32 + 2 * PAD as u32))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use dbus::arg::Variant;
        use dbus::channel::{MatchingReceiver, Sender};
        use dbus::message::MatchRule;
        use std::process::Command;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        #[test]
        fn padding_keeps_negative_screen_origins_and_rejects_bad_extents() {
            assert_eq!(padded((2, 4, 31, 17), (-1920, 100)), Ok(WindowRect::new(-1926, 96, 47, 33)));
            for bounds in [(0, 0, 0, 2), (0, 0, 4, -1), (i32::MIN, 0, 10, 10), (i32::MAX, 0, 2, 2)] {
                assert_eq!(padded(bounds, (1, 0)), Err(ProbeError));
            }
        }

        fn blocked_query(pid: u32) -> Query {
            use crate::{
                DisplayInfo, PrivacyPolicy, ResolveContext, WindowInfo, WindowQuery, WindowTrackingCapability,
            };
            let window = |id, x, is_self| WindowInfo {
                id: WindowId(id),
                z_index: id as u32,
                bounds: WindowRect::new(x, 0, 100, 40),
                pid: Some(pid),
                is_visible: true,
                is_self,
                ..WindowInfo::default()
            };
            let now = Instant::now();
            let snapshot = |serial, windows| {
                Arc::new(
                    WindowSnapshot::new(
                        serial,
                        WindowQuery {
                            windows,
                            taken_at: now,
                            capability: WindowTrackingCapability::Full,
                            shown_workspaces: vec![],
                            focus_known: true,
                            popups_known: true,
                        },
                    )
                    .unwrap(),
                )
            };
            let mut policy = PrivacyPolicy::default();
            policy.shields.mask_self = true;
            let context = ResolveContext {
                now,
                pixels_at: now,
                display: &DisplayInfo {
                    id: 1,
                    name: "test".into(),
                    x: 0,
                    y: 0,
                    width: 200,
                    height: 100,
                    scale_factor: 1.0,
                    is_primary: true,
                },
                max_snapshot_age: BUDGET,
                known_windows: &Default::default(),
                excluded_workspaces: &Default::default(),
                excluded_displays: &[],
                overlay_window: None,
            };
            let before = snapshot(1, vec![window(1, 0, true), window(2, 100, false)]);
            let latest = snapshot(2, vec![window(2, 100, false)]);
            let bracket = [before, latest.clone()];
            let captured = ProtectedSet::resolve_bracket(&policy, &bracket, &context).unwrap();
            let current = ProtectedSet::resolve(&policy, Some(&latest), &context).unwrap();
            policy.shields.mask_password_fields = true;
            policy.shields.redact_secret_patterns = true;
            Query::capture(&policy, &current, &[latest], &captured, &bracket).unwrap()
        }

        #[test]
        fn password_and_secret_scans_on_an_isolated_accessibility_bus() {
            const CHILD: &str = "OPENDYV_TEST_PRIVATE_AT_SPI";
            if std::env::var_os(CHILD).is_none() {
                let result = Command::new("dbus-run-session")
                    .arg("--")
                    .arg(std::env::current_exe().unwrap())
                    .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
                    .env(CHILD, "1")
                    .output();
                if let Err(error) = &result
                    && error.kind() == std::io::ErrorKind::NotFound
                {
                    return;
                }
                let output = result.unwrap();
                for stream in [&output.stdout, &output.stderr] {
                    assert!(!String::from_utf8_lossy(stream).contains("Bearer example"));
                }
                assert!(output.status.success(), "isolated AT-SPI scan failed");
                return;
            }
            tracing_subscriber::fmt().with_max_level(tracing::Level::TRACE).init();
            let service = Connection::new_session().unwrap();
            for name in [BUS, REGISTRY] {
                service.request_name(name, false, false, true).unwrap();
            }
            let enabled = Arc::new(AtomicBool::new(false));
            let calls = Arc::new(AtomicUsize::new(0));
            let fallback = Arc::new(AtomicBool::new(false));
            let no_range = fallback.clone();
            let pem = Arc::new(AtomicBool::new(false));
            let private_key = pem.clone();
            let active = enabled.clone();
            let reads = calls.clone();
            let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap();
            let owner = service.unique_name().to_string();
            service.start_receive(
                MatchRule::new_method_call(),
                Box::new(move |msg, conn| {
                    let path = msg.path().unwrap().to_string();
                    if path.starts_with("/app") {
                        reads.fetch_add(1, Ordering::Relaxed);
                    }
                    let text = if private_key.load(Ordering::Relaxed) {
                        "-----BEGIN PRIVATE KEY-----\nsynthetic"
                    } else {
                        "😀 Bearer example"
                    };
                    let count = text.chars().count() as i32;
                    let reply = msg.method_return();
                    let result = match msg.member().unwrap().to_string().as_str() {
                        "Get" if path == "/app/ordinary" => {
                            assert_eq!(msg.read2::<String, String>().unwrap(), (TEXT.into(), "CharacterCount".into()));
                            reply.append1(Variant(count))
                        }
                        "Get" => reply.append1(Variant(active.load(Ordering::Relaxed))),
                        "GetInterfaces" => {
                            assert_eq!(path, "/app/ordinary");
                            reply.append1(vec![TEXT])
                        }
                        "GetText" => {
                            assert_eq!(msg.read2::<i32, i32>().unwrap(), (0, count));
                            reply.append1(text)
                        }
                        "GetRangeExtents" => {
                            assert_eq!(msg.read3::<i32, i32, u32>().unwrap(), (2, 16, 1));
                            let width = if no_range.load(Ordering::Relaxed) { 0i32 } else { 25 };
                            reply.append3(30i32, 40i32, width).append1(10i32)
                        }
                        "GetAddress" => reply.append1(address.clone()),
                        "GetChildren" => {
                            let paths: &[&str] = match path.as_str() {
                                ROOT => &["/app"],
                                "/app" => &["/app/field", "/app/hidden", "/app/ordinary"],
                                _ => &[],
                            };
                            reply.append1(
                                paths.iter().map(|p| (owner.clone(), Path::new(*p).unwrap())).collect::<Vec<Node>>(),
                            )
                        }
                        "GetState" => {
                            let state: u32 = match path.as_str() {
                                "/app/field" => (1 << 30) | (1 << 25) | (1 << 12),
                                "/app/ordinary" => (1 << 30) | (1 << 25),
                                "/app/hidden" => 1 << 30,
                                _ => 0,
                            };
                            reply.append1(vec![state, 0])
                        }
                        "GetRole" => reply.append1(if path == "/app/ordinary" { 61u32 } else { 40u32 }),
                        "GetExtents" => {
                            let mode = msg.read1::<u32>().unwrap();
                            assert!(path == "/app/field" || path == "/app/ordinary");
                            reply.append1((if mode == 0 { -10i32 } else { 10 }, 20i32, 60i32, 30i32))
                        }
                        _ => panic!("unexpected metadata read"),
                    };
                    conn.send(result).unwrap();
                    true
                }),
            );
            let stop = Arc::new(AtomicBool::new(false));
            let done = stop.clone();
            let server = std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    service.process(Duration::from_millis(10)).unwrap();
                }
            });
            assert!(!at_spi_available());
            enabled.store(true, Ordering::Relaxed);
            assert!(at_spi_available());
            let pid = std::process::id();
            let probe = Probe::default();
            let mut query = blocked_query(pid);
            assert_eq!(probe.read(query.clone()).unwrap().rects, [(WindowRect::new(100, 0, 100, 40), "Password")]);
            assert_eq!(calls.load(Ordering::Relaxed), 0);
            query = Query { masks: true, ..Query::default() };
            assert_eq!(is_focused_node_password(), Ok(true));
            assert_eq!(probe.read(query.clone()).unwrap().rects, [(WindowRect::new(-18, 12, 76, 46), "Password")]);
            query.origins = Some(BTreeMap::from([(pid, vec![(100, 200)])]));
            assert_eq!(probe.read(query.clone()).unwrap().rects, [(WindowRect::new(102, 212, 76, 46), "Password")]);
            query.masks = false;
            query.secrets = Some(SecretPatterns::default());
            assert_eq!(probe.read(query.clone()).unwrap().rects, [(WindowRect::new(122, 232, 41, 26), "Secret")]);
            fallback.store(true, Ordering::Relaxed);
            assert_eq!(probe.read(query.clone()).unwrap().rects, [(WindowRect::new(102, 212, 76, 46), "Secret")]);
            fallback.store(false, Ordering::Relaxed);
            pem.store(true, Ordering::Relaxed);
            assert_eq!(probe.read(query.clone()).unwrap().rects, [(WindowRect::new(102, 212, 76, 46), "Secret")]);
            enabled.store(false, Ordering::Relaxed);
            assert!(probe.read(query).is_err());
            stop.store(true, Ordering::Relaxed);
            server.join().unwrap();
        }
    }
}
