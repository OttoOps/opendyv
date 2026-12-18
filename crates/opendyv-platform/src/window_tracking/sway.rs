use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::{
    ShownWorkspace, WindowId, WindowInfo, WindowQuery, WindowRect, WindowTracker, WindowTrackingCapability, WindowType,
    executable_name, io_error_class, is_auth_prompt_window, is_notification_window, is_own_process,
};
use crate::display::DisplayInfo;
use crate::display::net_deadline::{UnixTarget, connect_unix_with_deadline};

const QUERY_TIMEOUT: Duration = Duration::from_secs(2);
const MAGIC: &[u8; 6] = b"i3-ipc";
const HEADER_LEN: usize = 14;
const GET_WORKSPACES: u32 = 1;
const GET_TREE: u32 = 4;
const MAX_REPLY_BYTES: usize = 64 << 20;
const READ_ATTEMPTS: usize = 3;
const SCRATCHPAD_OUTPUT: &str = "__i3";

/// Reads windows from sway's IPC socket: `GET_WORKSPACES`, then `GET_TREE`. Sway reports
/// top-level windows only, never xdg-popup or layer-shell surfaces, so readings set
/// `popups_known` to false.
pub struct SwayWindowTracker {
    socket: PathBuf,
    compositor: Compositor,
    displays: Mutex<Displays>,
    session: Mutex<Option<UnixStream>>,
}

enum Compositor {
    Env,
    Socket(PathBuf),
}

enum Displays {
    Fixed(Vec<DisplayInfo>),
    Discovered { outputs: Option<Vec<(String, WindowRect)>>, displays: Vec<DisplayInfo> },
}

impl SwayWindowTracker {
    /// The tracker for this session: sway at `$SWAYSOCK`, which must be the compositor that serves
    /// the session's Wayland display. Display ids come from display discovery.
    pub fn from_env() -> Result<Self, String> {
        let socket = std::env::var_os("SWAYSOCK").filter(|value| !value.is_empty()).ok_or("$SWAYSOCK is not set")?;
        Ok(Self::with(
            PathBuf::from(socket),
            Compositor::Env,
            Displays::Discovered { outputs: None, displays: Vec::new() },
        ))
    }

    /// A tracker on `socket`, such as a ghost desktop's own `sway-ipc.*.sock`, for the compositor
    /// that serves `wayland_socket` and shows `displays`. It never reads `$SWAYSOCK`.
    pub fn new(socket: impl Into<PathBuf>, wayland_socket: impl Into<PathBuf>, displays: Vec<DisplayInfo>) -> Self {
        Self::with(socket.into(), Compositor::Socket(wayland_socket.into()), Displays::Fixed(displays))
    }

    fn with(socket: PathBuf, compositor: Compositor, displays: Displays) -> Self {
        Self { socket, compositor, displays: Mutex::new(displays), session: Mutex::new(None) }
    }

    /// Connects to the IPC socket and checks that the process listening on it also serves the
    /// Wayland display, so a stray `$SWAYSOCK` cannot describe another compositor's windows.
    fn connect(&self, deadline: Instant) -> Result<UnixStream, String> {
        let compositor = self.compositor_pid(deadline)?;
        let stream = connect(&self.socket, deadline)
            .map_err(|error| format!("cannot connect to sway IPC: {}", io_error_class(error.kind())))?;
        let owner = peer_pid(stream.as_fd())
            .map_err(|error| format!("cannot identify the sway IPC server: {}", peer_pid_error_class(error)))?;
        if owner != compositor {
            return Err("the sway IPC socket belongs to another compositor than the Wayland display".into());
        }
        Ok(stream)
    }

    fn compositor_pid(&self, deadline: Instant) -> Result<u32, String> {
        let unidentified =
            |error: PeerPidError| format!("cannot identify the Wayland compositor: {}", peer_pid_error_class(error));
        let path = match &self.compositor {
            Compositor::Socket(path) => path.clone(),
            Compositor::Env => {
                if crate::display::inherited_wayland_connection().is_none()
                    && crate::display::has_nonempty_env("WAYLAND_SOCKET")
                {
                    crate::display::list_displays()
                        .map_err(|_| "cannot connect to the inherited Wayland display".to_owned())?;
                }
                if let Some(connection) = crate::display::inherited_wayland_connection() {
                    let backend = connection.backend();
                    return peer_pid(backend.poll_fd()).map_err(unidentified);
                }
                wayland_display_path()?
            }
        };
        let stream = connect(&path, deadline)
            .map_err(|error| format!("cannot connect to the Wayland display: {}", io_error_class(error.kind())))?;
        peer_pid(stream.as_fd()).map_err(unidentified)
    }

    fn displays_for(&self, reading: &Reading) -> Result<Vec<DisplayInfo>, String> {
        let mut displays = self.displays.lock().unwrap_or_else(PoisonError::into_inner);
        match &mut *displays {
            Displays::Fixed(displays) => Ok(displays.clone()),
            Displays::Discovered { outputs, displays } => {
                if outputs.as_ref() != Some(&reading.outputs) {
                    *displays = crate::display::list_displays()
                        .map_err(|_| "cannot list the displays sway shows".to_owned())?;
                    *outputs = Some(reading.outputs.clone());
                }
                Ok(displays.clone())
            }
        }
    }
}

impl WindowTracker for SwayWindowTracker {
    fn source(&self) -> Option<super::WindowSource> {
        Some(super::WindowSource::Sway)
    }

    fn capability(&self) -> WindowTrackingCapability {
        WindowTrackingCapability::Full
    }

    fn query(&self) -> Result<WindowQuery, String> {
        let deadline = Instant::now() + QUERY_TIMEOUT;
        let mut slot = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        let mut stream = match slot.take() {
            Some(stream) => stream,
            None => self.connect(deadline)?,
        };
        let reading = read(&mut stream, deadline)?;
        *slot = Some(stream);
        drop(slot);
        let displays = self.displays_for(&reading)?;
        Ok(reading.assemble(&displays))
    }
}

impl std::fmt::Debug for SwayWindowTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwayWindowTracker").field("socket", &self.socket).finish_non_exhaustive()
    }
}

fn wayland_display_path() -> Result<PathBuf, String> {
    let name =
        std::env::var_os("WAYLAND_DISPLAY").filter(|value| !value.is_empty()).unwrap_or_else(|| "wayland-0".into());
    let path = PathBuf::from(name);
    if path.is_absolute() {
        return Ok(path);
    }
    let runtime =
        std::env::var_os("XDG_RUNTIME_DIR").filter(|value| !value.is_empty()).ok_or("$XDG_RUNTIME_DIR is not set")?;
    Ok(PathBuf::from(runtime).join(path))
}

fn connect(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
    let stream = connect_unix_with_deadline(UnixTarget::Path(path.as_os_str().as_bytes()), deadline)?;
    stream.set_nonblocking(false)?;
    Ok(stream)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeerPidError {
    Io(io::ErrorKind),
    MissingPid,
}

fn peer_pid_error_class(error: PeerPidError) -> &'static str {
    match error {
        PeerPidError::Io(kind) => io_error_class(kind),
        PeerPidError::MissingPid => "the socket's server has no process id",
    }
}

fn json_error_class(category: serde_json::error::Category) -> &'static str {
    match category {
        serde_json::error::Category::Io => "I/O error",
        serde_json::error::Category::Syntax => "invalid JSON syntax",
        serde_json::error::Category::Data => "unexpected JSON shape",
        serde_json::error::Category::Eof => "unexpected end of JSON",
    }
}

fn peer_pid(fd: BorrowedFd<'_>) -> Result<u32, PeerPidError> {
    let mut credentials = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: credentials and length are writable and sized for getsockopt(SO_PEERCRED).
    let result = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &raw mut length,
        )
    };
    if result != 0 {
        return Err(PeerPidError::Io(io::Error::last_os_error().kind()));
    }
    u32::try_from(credentials.pid).ok().filter(|&pid| pid != 0).ok_or(PeerPidError::MissingPid)
}

fn read(stream: &mut UnixStream, deadline: Instant) -> Result<Reading, String> {
    for _ in 0..READ_ATTEMPTS {
        let taken_at = Instant::now();
        let workspaces: Vec<IpcWorkspace> = request(stream, GET_WORKSPACES, deadline)?;
        let tree: Node = request(stream, GET_TREE, deadline)?;
        if let Ok(reading) = Reading::new(taken_at, &tree, &workspaces) {
            return Ok(reading);
        }
    }
    Err("sway's workspaces changed during every reading".into())
}

fn request<T: DeserializeOwned>(stream: &mut UnixStream, kind: u32, deadline: Instant) -> Result<T, String> {
    let name = if kind == GET_TREE { "GET_TREE" } else { "GET_WORKSPACES" };
    let failed = |error: io::Error| {
        let detail = match error.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => "sway did not answer in time",
            kind => io_error_class(kind),
        };
        format!("sway IPC {name} failed: {detail}")
    };
    let mut message = Vec::with_capacity(HEADER_LEN);
    message.extend_from_slice(MAGIC);
    message.extend_from_slice(&0u32.to_ne_bytes());
    message.extend_from_slice(&kind.to_ne_bytes());
    write_all(stream, &message, deadline).map_err(failed)?;
    let mut header = [0u8; HEADER_LEN];
    read_exact(stream, &mut header, deadline).map_err(failed)?;
    let (magic, rest) = header.split_at(MAGIC.len());
    let (length, reply) = rest.split_at(4);
    let length = u32::from_ne_bytes(length.try_into().expect("four bytes")) as usize;
    let reply = u32::from_ne_bytes(reply.try_into().expect("four bytes"));
    if magic != MAGIC || reply != kind {
        return Err(format!("sway IPC {name} returned an unexpected header"));
    }
    if length > MAX_REPLY_BYTES {
        return Err(format!("sway IPC {name} reply is larger than {MAX_REPLY_BYTES} bytes"));
    }
    let mut body = vec![0u8; length];
    read_exact(stream, &mut body, deadline).map_err(failed)?;
    serde_json::from_slice(&body)
        .map_err(|error| format!("sway IPC {name} reply cannot be read: {}", json_error_class(error.classify())))
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "sway did not answer in time"));
    }
    Ok(left)
}

fn timed_out(error: io::Error) -> io::Error {
    match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
            io::Error::new(io::ErrorKind::TimedOut, "sway did not answer in time")
        }
        _ => error,
    }
}

fn write_all(stream: &mut UnixStream, mut bytes: &[u8], deadline: Instant) -> io::Result<()> {
    while !bytes.is_empty() {
        stream.set_write_timeout(Some(remaining(deadline)?))?;
        match stream.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => bytes = &bytes[written..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(timed_out(error)),
        }
    }
    Ok(())
}

fn read_exact(stream: &mut UnixStream, mut buffer: &mut [u8], deadline: Instant) -> io::Result<()> {
    while !buffer.is_empty() {
        stream.set_read_timeout(Some(remaining(deadline)?))?;
        match stream.read(buffer) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => buffer = &mut buffer[read..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(timed_out(error)),
        }
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
struct IpcWorkspace {
    name: String,
    visible: bool,
    output: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum NodeKind {
    Root,
    Output,
    Workspace,
    Con,
    FloatingCon,
}

#[derive(Debug, Deserialize)]
struct Node {
    id: u64,
    #[serde(rename = "type")]
    kind: NodeKind,
    #[serde(default)]
    name: Option<String>,
    rect: IpcRect,
    #[serde(default)]
    deco_rect: IpcRect,
    #[serde(default)]
    window_rect: IpcRect,
    #[serde(default)]
    layout: Option<String>,
    #[serde(default)]
    focused: bool,
    #[serde(default)]
    fullscreen_mode: u8,
    #[serde(default)]
    nodes: Vec<Node>,
    #[serde(default)]
    floating_nodes: Vec<Node>,
    #[serde(default)]
    shell: Option<String>,
    #[serde(default)]
    pid: Option<i64>,
    #[serde(default)]
    app_id: Option<String>,
    #[serde(default)]
    window: Option<u64>,
    #[serde(default)]
    window_properties: Option<WindowProperties>,
    #[serde(default)]
    visible: Option<bool>,
    #[serde(default)]
    sticky: bool,
}

impl Node {
    fn is_container(&self) -> bool {
        matches!(self.kind, NodeKind::Con | NodeKind::FloatingCon)
    }

    fn is_view(&self) -> bool {
        self.is_container() && self.shell.is_some()
    }

    fn children(&self) -> impl Iterator<Item = &Node> {
        self.nodes.iter().chain(&self.floating_nodes)
    }

    fn has_layout(&self, layout: &str) -> bool {
        self.layout.as_deref() == Some(layout)
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
struct IpcRect {
    x: i64,
    y: i64,
    width: i64,
    height: i64,
}

#[derive(Debug, Default, Deserialize)]
struct WindowProperties {
    #[serde(default)]
    class: Option<String>,
    #[serde(default)]
    instance: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    transient_for: Option<u64>,
    #[serde(default)]
    window_type: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Layer {
    Fullscreen,
    Floating,
    Tiled,
    Hidden,
}

#[derive(Debug, Clone)]
struct View {
    window: WindowInfo,
    x11_window: Option<u64>,
    x11_transient_for: Option<u64>,
    layer: Layer,
    sticky: bool,
}

/// One consistent sway reading: windows from top to bottom, and the workspaces on screen with the
/// output each fills.
#[derive(Debug, Clone)]
struct Reading {
    taken_at: Instant,
    views: Vec<View>,
    shown_workspaces: Vec<ShownWorkspace>,
    outputs: Vec<(String, WindowRect)>,
}

#[derive(Clone, Copy)]
struct Place<'a> {
    workspace: Option<&'a Node>,
    floating: bool,
    sticky: bool,
    fullscreen: bool,
    titles_hidden: bool,
}

#[derive(Clone, Copy)]
struct Parent<'a> {
    node: &'a Node,
    siblings: usize,
    origin: (i64, i64),
}

struct Walk {
    with_visible: BTreeSet<u64>,
    views: Vec<View>,
}

impl Reading {
    fn new(taken_at: Instant, tree: &Node, workspaces: &[IpcWorkspace]) -> Result<Self, String> {
        let mut with_visible = BTreeSet::new();
        mark_visible(tree, &mut with_visible);
        let mut walk = Walk { with_visible, views: Vec::new() };
        let place = Place {
            workspace: None,
            floating: false,
            sticky: false,
            fullscreen: false,
            titles_hidden: has_fullscreen(tree, 2),
        };
        walk.visit(tree, None, place);
        let mut views = walk.views;
        views.sort_by_key(|view| view.layer);

        let output_nodes: Vec<&Node> = tree
            .nodes
            .iter()
            .filter(|node| node.kind == NodeKind::Output && node.name.as_deref() != Some(SCRATCHPAD_OUTPUT))
            .collect();
        let mut outputs: Vec<(String, WindowRect)> =
            output_nodes.iter().map(|node| (node.name.clone().unwrap_or_default(), rect(node.rect))).collect();
        outputs.sort_by(|a, b| a.0.cmp(&b.0));

        let mut shown_workspaces = Vec::new();
        let mut shown_outputs = BTreeSet::new();
        for workspace in workspaces.iter().filter(|workspace| workspace.visible) {
            let output = output_nodes
                .iter()
                .find(|node| node.name.as_deref() == Some(workspace.output.as_str()))
                .filter(|node| {
                    node.nodes.iter().any(|child| {
                        child.kind == NodeKind::Workspace && child.name.as_deref() == Some(workspace.name.as_str())
                    })
                })
                .ok_or_else(|| {
                    format!("workspace {:?} is not on output {:?} in the tree", workspace.name, workspace.output)
                })?;
            if !shown_outputs.insert(workspace.output.as_str()) {
                return Err(format!("output {:?} shows two workspaces", workspace.output));
            }
            shown_workspaces.push(ShownWorkspace { name: workspace.name.clone(), bounds: rect(output.rect) });
        }
        let shown: BTreeSet<&str> = shown_workspaces.iter().map(|workspace| workspace.name.as_str()).collect();
        if let Some(view) = views.iter().find(|view| {
            view.layer != Layer::Hidden
                && !view.sticky
                && !view.window.workspace.as_deref().is_some_and(|name| shown.contains(name))
        }) {
            return Err(format!("window {} is visible on a workspace that is not shown", view.window.id));
        }
        Ok(Self { taken_at, views, shown_workspaces, outputs })
    }

    fn assemble(&self, displays: &[DisplayInfo]) -> WindowQuery {
        let by_x11: BTreeMap<u64, WindowId> =
            self.views.iter().filter_map(|view| Some((view.x11_window?, view.window.id))).collect();
        let windows = self
            .views
            .iter()
            .enumerate()
            .map(|(z_index, view)| {
                let mut window = view.window.clone();
                window.z_index = u32::try_from(z_index).unwrap_or(u32::MAX);
                window.display = window.bounds.best_display(displays);
                window.transient_for = view.x11_transient_for.and_then(|id| by_x11.get(&id).copied());
                window
            })
            .collect();
        WindowQuery {
            taken_at: self.taken_at,
            capability: WindowTrackingCapability::Full,
            windows,
            shown_workspaces: self.shown_workspaces.clone(),
            focus_known: true,
            popups_known: false,
        }
    }
}

fn mark_visible(node: &Node, with_visible: &mut BTreeSet<u64>) -> bool {
    let mut any = node.is_view() && node.visible == Some(true);
    for child in node.children() {
        any |= mark_visible(child, with_visible);
    }
    if any {
        with_visible.insert(node.id);
    }
    any
}

fn has_fullscreen(node: &Node, mode: u8) -> bool {
    (node.is_container() && node.fullscreen_mode == mode) || node.children().any(|child| has_fullscreen(child, mode))
}

impl Walk {
    fn visit<'a>(&mut self, node: &'a Node, parent: Option<Parent<'a>>, mut place: Place<'a>) {
        match node.kind {
            NodeKind::Workspace => {
                place.workspace = Some(node);
                place.titles_hidden |= has_fullscreen(node, 1);
            }
            NodeKind::FloatingCon => {
                place.floating = true;
                place.sticky |= node.sticky;
            }
            NodeKind::Root | NodeKind::Output | NodeKind::Con => {}
        }
        place.fullscreen |= node.is_container() && node.fullscreen_mode != 0;
        if node.is_view() {
            self.views.push(self.view(node, parent, place));
        }
        let origin = (node.rect.x, node.rect.y.saturating_sub(title_band(node, parent)));
        let mut tiled: Vec<&Node> = node.nodes.iter().collect();
        tiled.sort_by_key(|child| self.with_visible.contains(&child.id));
        for child in tiled {
            self.visit(child, Some(Parent { node, siblings: node.nodes.len(), origin }), place);
        }
        for child in node.floating_nodes.iter().rev() {
            self.visit(child, Some(Parent { node, siblings: node.floating_nodes.len(), origin }), place);
        }
    }

    /// A hidden tab still shows its title in its parent's tab bar, at `deco_rect` from the parent's
    /// corner, so it counts as shown there.
    fn view(&self, node: &Node, parent: Option<Parent<'_>>, place: Place<'_>) -> View {
        let area = node.rect;
        let top = area.y.saturating_sub(title_band(node, parent));
        let whole = WindowRect::from_edges(area.x, top, area.x + area.width, area.y + area.height);
        let deco = node.deco_rect;
        let title_bar = parent.map_or_else(WindowRect::default, |parent| {
            let (x, y) = (parent.origin.0.saturating_add(deco.x), parent.origin.1.saturating_add(deco.y));
            WindowRect::from_edges(x, y, x.saturating_add(deco.width), y.saturating_add(deco.height))
        });
        let visible = node.visible == Some(true);
        let tabbed = parent.is_some_and(|parent| {
            (parent.node.has_layout("tabbed") || parent.node.has_layout("stacked"))
                && self.with_visible.contains(&parent.node.id)
        });
        let titled = !visible && tabbed && !place.titles_hidden && !title_bar.is_empty();
        let layer = match (visible || titled, place.fullscreen, place.floating) {
            (false, _, _) => Layer::Hidden,
            (true, true, _) => Layer::Fullscreen,
            (true, false, true) => Layer::Floating,
            (true, false, false) => Layer::Tiled,
        };
        let properties = node.window_properties.as_ref();
        let pid = node.pid.and_then(|pid| u32::try_from(pid).ok()).filter(|&pid| pid != 0);
        let window_type = properties
            .and_then(|properties| properties.window_type.as_deref())
            .and_then(|kind| WindowType::from_ewmh(&format!("_NET_WM_WINDOW_TYPE_{}", kind.to_ascii_uppercase())))
            .unwrap_or_default();
        let mut window = WindowInfo {
            id: WindowId(node.id),
            lifetime: Some(node.id),
            app_id: node.app_id.clone().filter(|app_id| !app_id.is_empty()),
            wm_class: properties.and_then(|properties| properties.class.clone()),
            wm_instance: properties.and_then(|properties| properties.instance.clone()),
            executable: pid.and_then(executable_name),
            title: node.name.clone().or_else(|| properties.and_then(|properties| properties.title.clone())),
            pid,
            client_origin: Some((
                rect(area).x.saturating_add(rect(node.window_rect).x),
                rect(area).y.saturating_add(rect(node.window_rect).y),
            )),
            bounds: if titled { title_bar } else { whole },
            workspace: place.workspace.and_then(|workspace| workspace.name.clone()),
            window_type,
            is_focused: node.focused,
            is_visible: visible || titled,
            is_self: is_own_process(pid),
            ..WindowInfo::default()
        };
        window.is_notification = is_notification_window(window.window_type, &window.identity());
        window.is_auth_prompt = is_auth_prompt_window(&window.identity());
        View {
            window,
            x11_window: node.window.filter(|&id| id != 0),
            x11_transient_for: properties.and_then(|properties| properties.transient_for).filter(|&id| id != 0),
            layer,
            sticky: place.sticky,
        }
    }
}

/// How far sway moved a container's `rect` down past its title bar: in a stacked parent, past the
/// title bar of every sibling. Other nodes keep their whole box in `rect`.
fn title_band(node: &Node, parent: Option<Parent<'_>>) -> i64 {
    if !node.is_container() {
        return 0;
    }
    let stacked = parent.is_some_and(|parent| parent.node.has_layout("stacked"));
    let titles = if stacked { parent.map_or(1, |parent| parent.siblings) } else { 1 };
    node.deco_rect.height.max(0).saturating_mul(i64::try_from(titles).unwrap_or(i64::MAX))
}

fn rect(rect: IpcRect) -> WindowRect {
    WindowRect::from_edges(rect.x, rect.y, rect.x.saturating_add(rect.width), rect.y.saturating_add(rect.height))
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;
    use std::thread::{self, JoinHandle};

    use serde_json::{Value, json};

    use super::*;
    use crate::window_tracking::{WindowSnapshot, WindowSnapshotPublisher, WindowSourceUnavailable};

    const OUTPUT: (i64, i64, i64, i64) = (0, 0, 1280, 720);

    fn rect_json((x, y, width, height): (i64, i64, i64, i64)) -> Value {
        json!({"x": x, "y": y, "width": width, "height": height})
    }

    fn view(id: u64, app_id: &str, rect: (i64, i64, i64, i64), deco: (i64, i64, i64, i64), visible: bool) -> Value {
        json!({
            "id": id, "type": "con", "name": format!("{app_id} title"), "rect": rect_json(rect),
            "deco_rect": rect_json(deco), "layout": "none", "focused": false, "fullscreen_mode": 0,
            "nodes": [], "floating_nodes": [], "shell": "xdg_shell", "pid": 0, "app_id": app_id,
            "window": null, "visible": visible,
        })
    }

    fn container(id: u64, layout: &str, rect: (i64, i64, i64, i64), nodes: Vec<Value>) -> Value {
        json!({
            "id": id, "type": "con", "name": null, "rect": rect_json(rect), "deco_rect": rect_json((0, 0, 0, 0)),
            "layout": layout, "focused": false, "fullscreen_mode": 0, "nodes": nodes, "floating_nodes": [],
        })
    }

    fn workspace(id: u64, name: &str, layout: &str, nodes: Vec<Value>, floating: Vec<Value>) -> Value {
        json!({
            "id": id, "type": "workspace", "name": name, "rect": rect_json(OUTPUT), "layout": layout,
            "focused": false, "nodes": nodes, "floating_nodes": floating,
        })
    }

    fn output(id: u64, name: &str, rect: (i64, i64, i64, i64), workspaces: Vec<Value>) -> Value {
        json!({"id": id, "type": "output", "name": name, "rect": rect_json(rect), "layout": "output", "nodes": workspaces})
    }

    fn root(outputs: Vec<Value>) -> Value {
        json!({"id": 1, "type": "root", "name": "root", "rect": rect_json(OUTPUT), "layout": "splith", "nodes": outputs})
    }

    fn shown(names: &[(&str, &str, bool)]) -> Value {
        names
            .iter()
            .map(|&(name, output, visible)| json!({"name": name, "visible": visible, "output": output}))
            .collect()
    }

    fn reading(tree: &Value, workspaces: &Value) -> Result<Reading, String> {
        let tree: Node = serde_json::from_value(tree.clone()).unwrap();
        let workspaces: Vec<IpcWorkspace> = serde_json::from_value(workspaces.clone()).unwrap();
        Reading::new(Instant::now(), &tree, &workspaces)
    }

    fn headless() -> DisplayInfo {
        DisplayInfo {
            id: 7,
            name: "HEADLESS-1".into(),
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
            scale_factor: 1.0,
            is_primary: true,
        }
    }

    fn desktop() -> (Value, Value) {
        let mut editor = view(10, "org.example.editor", (0, 20, 640, 700), (0, 0, 640, 20), true);
        editor["pid"] = json!(std::process::id());
        editor["window_rect"] = rect_json((2, 0, 636, 698));
        let vault = view(12, "org.example.vault", (640, 20, 640, 700), (0, 0, 320, 20), false);
        let mut chat = view(13, "org.example.chat", (640, 20, 640, 700), (320, 0, 320, 20), true);
        chat["focused"] = json!(true);
        let tabs = container(11, "tabbed", (640, 0, 640, 720), vec![vault, chat]);
        let mut term = view(20, "", (100, 120, 300, 200), (100, 100, 300, 20), true);
        term["type"] = json!("floating_con");
        term["shell"] = json!("xwayland");
        term["app_id"] = Value::Null;
        term["window"] = json!(0x40_0001);
        term["window_properties"] =
            json!({"class": "XTerm", "instance": "xterm", "title": "xterm", "window_type": "normal"});
        let mut dialog = view(21, "", (150, 150, 200, 100), (0, 0, 0, 0), true);
        dialog["type"] = json!("floating_con");
        dialog["shell"] = json!("xwayland");
        dialog["app_id"] = Value::Null;
        dialog["name"] = Value::Null;
        dialog["window"] = json!(0x40_0002);
        dialog["window_properties"] =
            json!({"class": "XTerm", "title": "Confirm", "transient_for": 0x40_0001, "window_type": "dialog"});
        let one = workspace(3, "1", "splith", vec![editor, tabs], vec![term, dialog]);
        let mail = view(30, "org.example.mail", (0, 0, 1280, 720), (0, 0, 0, 0), false);
        let two = workspace(4, "2", "splith", vec![mail], Vec::new());
        let mut stashed = view(40, "org.example.notes", (0, 0, 500, 400), (0, 0, 0, 0), false);
        stashed["type"] = json!("floating_con");
        let scratch = workspace(5, "__i3_scratch", "splith", Vec::new(), vec![stashed]);
        let tree = root(vec![
            output(2, "__i3", (0, 0, 1280, 720), vec![scratch]),
            output(6, "HEADLESS-1", OUTPUT, vec![one, two]),
        ]);
        (tree, shown(&[("1", "HEADLESS-1", true), ("2", "HEADLESS-1", false)]))
    }

    fn ids(query: &WindowQuery) -> Vec<u64> {
        query.windows.iter().map(|window| window.id.0).collect()
    }

    fn window(query: &WindowQuery, id: u64) -> &WindowInfo {
        query.windows.iter().find(|window| window.id.0 == id).unwrap()
    }

    #[test]
    fn a_reading_lists_toplevels_top_down_with_their_decorations() {
        let (tree, workspaces) = desktop();
        let query = reading(&tree, &workspaces).unwrap().assemble(&[headless()]);
        assert_eq!(ids(&query), [21, 20, 10, 12, 13, 40, 30]);
        assert_eq!(query.windows.iter().map(|window| window.z_index).collect::<Vec<_>>(), [0, 1, 2, 3, 4, 5, 6]);
        assert!(query.focus_known && !query.popups_known);
        assert_eq!(query.capability, WindowTrackingCapability::Full);
        assert_eq!(
            query.shown_workspaces,
            [ShownWorkspace { name: "1".into(), bounds: WindowRect::new(0, 0, 1280, 720) }]
        );

        let editor = window(&query, 10);
        assert_eq!(editor.bounds, WindowRect::new(0, 0, 640, 720));
        assert_eq!(editor.client_origin, Some((2, 20)));
        assert_eq!(editor.app_id.as_deref(), Some("org.example.editor"));
        assert_eq!(editor.title.as_deref(), Some("org.example.editor title"));
        assert_eq!(editor.pid, Some(std::process::id()));
        assert!(editor.is_self && editor.executable.is_some());
        assert!(editor.is_visible && !editor.is_focused && !editor.is_minimized);
        assert_eq!((editor.workspace.as_deref(), editor.display), (Some("1"), Some(7)));

        let chat = window(&query, 13);
        assert_eq!(chat.bounds, WindowRect::new(640, 0, 640, 720));
        assert!(chat.is_focused && chat.is_visible);
        let vault = window(&query, 12);
        assert_eq!(vault.bounds, WindowRect::new(640, 0, 320, 20), "a hidden tab shows only its own tab");
        assert!(vault.is_visible && !vault.is_focused);

        let term = window(&query, 20);
        assert_eq!(term.bounds, WindowRect::new(100, 100, 300, 220));
        assert_eq!((term.wm_class.as_deref(), term.wm_instance.as_deref()), (Some("XTerm"), Some("xterm")));
        assert_eq!((term.app_id.as_deref(), term.pid, term.window_type), (None, None, WindowType::Normal));
        let dialog = window(&query, 21);
        assert_eq!(dialog.bounds, WindowRect::new(150, 150, 200, 100));
        assert_eq!((dialog.window_type, dialog.transient_for), (WindowType::Dialog, Some(WindowId(20))));
        assert_eq!(dialog.title.as_deref(), Some("Confirm"));

        let mail = window(&query, 30);
        assert!(!mail.is_visible && !mail.is_minimized);
        assert_eq!(mail.workspace.as_deref(), Some("2"));
        let notes = window(&query, 40);
        assert_eq!((notes.is_visible, notes.workspace.as_deref()), (false, Some("__i3_scratch")));

        let snapshot = WindowSnapshot::new(1, query).unwrap();
        assert_eq!(snapshot.focused().unwrap().map(|window| window.id), Some(WindowId(13)));
        assert_eq!(snapshot.window_at(200, 160).unwrap().map(|window| window.id), Some(WindowId(21)));
        assert_eq!(snapshot.window_at(700, 10).unwrap().map(|window| window.id), Some(WindowId(12)));
        assert_eq!(snapshot.window_at(1000, 10).unwrap().map(|window| window.id), Some(WindowId(13)));
        assert_eq!(snapshot.window_at(700, 300).unwrap().map(|window| window.id), Some(WindowId(13)));
    }

    #[test]
    fn a_stacked_parent_puts_each_sibling_title_above_the_shown_window() {
        let children = (0..3)
            .map(|index| {
                view(10 + index, "org.example.app", (0, 60, 1280, 660), (0, 20 * index as i64, 1280, 20), index == 2)
            })
            .collect();
        let stack = container(9, "stacked", OUTPUT, children);
        let tree =
            root(vec![output(2, "HEADLESS-1", OUTPUT, vec![workspace(3, "1", "splith", vec![stack], Vec::new())])]);
        let query = reading(&tree, &shown(&[("1", "HEADLESS-1", true)])).unwrap().assemble(&[]);
        assert_eq!(ids(&query), [10, 11, 12]);
        assert_eq!(window(&query, 12).bounds, WindowRect::new(0, 0, 1280, 720));
        for (id, top) in [(10, 0), (11, 20)] {
            assert_eq!(window(&query, id).bounds, WindowRect::new(0, top, 1280, 20));
            assert!(window(&query, id).is_visible);
        }
        let snapshot = WindowSnapshot::new(1, query.clone()).unwrap();
        let at = |y| snapshot.window_at(500, y).unwrap().map(|window| window.id.0);
        assert_eq!([at(5), at(25), at(45), at(300)], [Some(10), Some(11), Some(12), Some(12)]);
        assert_eq!(window(&query, 12).display, None, "no display matches without a display list");
    }

    #[test]
    fn a_fullscreen_window_is_on_top_and_hides_the_tab_bar() {
        let hidden = view(10, "org.example.vault", (0, 20, 1280, 700), (0, 0, 640, 20), false);
        let mut cover = view(11, "org.example.video", (0, 0, 1280, 720), (0, 0, 0, 0), true);
        cover["fullscreen_mode"] = json!(1);
        let tabs = container(9, "tabbed", OUTPUT, vec![hidden, cover]);
        let floating = view(20, "org.example.float", (10, 10, 100, 100), (0, 0, 0, 0), false);
        let ws = workspace(3, "1", "splith", vec![tabs], vec![floating]);
        let tree = root(vec![output(2, "HEADLESS-1", OUTPUT, vec![ws])]);
        let query = reading(&tree, &shown(&[("1", "HEADLESS-1", true)])).unwrap().assemble(&[]);
        assert_eq!(query.windows[0].id, WindowId(11));
        assert_eq!(query.windows[0].bounds, WindowRect::new(0, 0, 1280, 720));
        assert!(!window(&query, 10).is_visible && !window(&query, 20).is_visible);
    }

    #[test]
    fn a_reading_whose_workspaces_disagree_with_the_tree_is_refused() {
        let (tree, workspaces) = desktop();
        let moved = shown(&[("1", "HEADLESS-1", false), ("2", "HEADLESS-1", true)]);
        assert!(reading(&tree, &moved).unwrap_err().contains("not shown"));
        let missing = shown(&[("1", "HEADLESS-1", true), ("9", "HEADLESS-1", true)]);
        assert!(reading(&tree, &missing).unwrap_err().contains("\"9\""));
        let twice = shown(&[("1", "HEADLESS-1", true), ("2", "HEADLESS-1", true)]);
        assert!(reading(&tree, &twice).unwrap_err().contains("two workspaces"));
        let mut pinned = tree.clone();
        pinned["nodes"][1]["nodes"][1]["floating_nodes"] =
            json!([view(31, "org.example.video", (900, 500, 320, 180), (0, 0, 0, 0), true)]);
        assert!(reading(&pinned, &workspaces).unwrap_err().contains("not shown"));
        pinned["nodes"][1]["nodes"][1]["floating_nodes"][0]["type"] = json!("floating_con");
        pinned["nodes"][1]["nodes"][1]["floating_nodes"][0]["sticky"] = json!(true);
        let query = reading(&pinned, &workspaces).unwrap().assemble(&[]);
        let video = window(&query, 31);
        assert!(video.is_visible, "sway shows a sticky window on every workspace of its output");
        let mut odd = tree.clone();
        odd["nodes"][1]["type"] = json!("dockarea");
        assert!(serde_json::from_value::<Node>(odd).is_err(), "an unknown node type fails the reading");
    }

    enum Reply {
        Json(u32, Value),
        Raw(Vec<u8>),
        Silence,
    }

    fn frame(kind: u32, body: &[u8]) -> Vec<u8> {
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&(body.len() as u32).to_ne_bytes());
        bytes.extend_from_slice(&kind.to_ne_bytes());
        bytes.extend_from_slice(body);
        bytes
    }

    fn serve(listener: UnixListener, connections: Vec<Vec<Reply>>) -> JoinHandle<Vec<u32>> {
        thread::spawn(move || {
            let mut asked = Vec::new();
            for replies in connections {
                let (mut stream, _) = listener.accept().unwrap();
                for reply in replies {
                    let mut header = [0u8; HEADER_LEN];
                    if stream.read_exact(&mut header).is_err() {
                        break;
                    }
                    assert_eq!(&header[..6], MAGIC);
                    assert_eq!(u32::from_ne_bytes(header[6..10].try_into().unwrap()), 0);
                    asked.push(u32::from_ne_bytes(header[10..14].try_into().unwrap()));
                    let bytes = match reply {
                        Reply::Json(kind, value) => frame(kind, value.to_string().as_bytes()),
                        Reply::Raw(bytes) => bytes,
                        Reply::Silence => {
                            thread::sleep(Duration::from_millis(400));
                            break;
                        }
                    };
                    let _ = stream.write_all(&bytes);
                }
            }
            asked
        })
    }

    fn pair(dir: &Path) -> (UnixListener, UnixListener, PathBuf, PathBuf) {
        let (sway, wayland) = (dir.join("sway-ipc.sock"), dir.join("wayland-1"));
        (UnixListener::bind(&sway).unwrap(), UnixListener::bind(&wayland).unwrap(), sway, wayland)
    }

    fn good() -> Vec<Reply> {
        let (tree, workspaces) = desktop();
        vec![Reply::Json(GET_WORKSPACES, workspaces), Reply::Json(GET_TREE, tree)]
    }

    #[test]
    fn the_tracker_reads_sway_over_ipc_and_keeps_its_connection() {
        let dir = tempfile::tempdir().unwrap();
        let (sway, wayland, sway_path, wayland_path) = pair(dir.path());
        let server = serve(sway, vec![good().into_iter().chain(good()).collect()]);
        let tracker = SwayWindowTracker::new(&sway_path, &wayland_path, vec![headless()]);
        assert_eq!(tracker.capability(), WindowTrackingCapability::Full);
        let first = tracker.query().unwrap();
        assert_eq!(ids(&first), [21, 20, 10, 12, 13, 40, 30]);
        assert_eq!(window(&first, 13).display, Some(7));
        assert_eq!(ids(&tracker.query().unwrap()), ids(&first));
        drop(tracker);
        assert_eq!(server.join().unwrap(), [GET_WORKSPACES, GET_TREE, GET_WORKSPACES, GET_TREE]);
        drop(wayland);
    }

    #[test]
    fn a_reading_retries_while_the_workspaces_change_then_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (sway, _wayland, sway_path, wayland_path) = pair(dir.path());
        let (tree, _) = desktop();
        let moved = shown(&[("1", "HEADLESS-1", false), ("2", "HEADLESS-1", true)]);
        let changing = |count| {
            (0..count)
                .flat_map(|_| [Reply::Json(GET_WORKSPACES, moved.clone()), Reply::Json(GET_TREE, tree.clone())])
                .collect::<Vec<_>>()
        };
        let settled: Vec<Reply> = changing(2).into_iter().chain(good()).collect();
        let server = serve(sway, vec![settled, changing(READ_ATTEMPTS)]);
        let tracker = SwayWindowTracker::new(&sway_path, &wayland_path, Vec::new());
        assert_eq!(ids(&tracker.query().unwrap()), [21, 20, 10, 12, 13, 40, 30]);
        drop(tracker);
        let tracker = SwayWindowTracker::new(&sway_path, &wayland_path, Vec::new());
        let error = tracker.query().unwrap_err();
        assert!(error.contains("changed during every reading"), "{error}");
        drop(tracker);
        assert_eq!(server.join().unwrap().len(), 2 * (3 + READ_ATTEMPTS));
    }

    #[test]
    fn a_broken_or_silent_server_fails_the_reading_in_bounded_time() {
        let dir = tempfile::tempdir().unwrap();
        let (sway, _wayland, sway_path, wayland_path) = pair(dir.path());
        let oversized = {
            let mut bytes = MAGIC.to_vec();
            bytes.extend_from_slice(&(MAX_REPLY_BYTES as u32 + 1).to_ne_bytes());
            bytes.extend_from_slice(&GET_WORKSPACES.to_ne_bytes());
            bytes
        };
        let server = serve(
            sway,
            vec![
                vec![Reply::Raw(frame(GET_WORKSPACES, b"[]")[..10].to_vec())],
                vec![Reply::Raw(frame(GET_TREE, b"[]"))],
                vec![Reply::Raw(
                    b"i3-ipX".iter().copied().chain(frame(GET_WORKSPACES, b"[]")[6..].iter().copied()).collect(),
                )],
                vec![Reply::Raw(oversized)],
                vec![Reply::Json(GET_WORKSPACES, json!({"not": "a list"}))],
                vec![Reply::Silence],
                good(),
            ],
        );
        let tracker = SwayWindowTracker::new(&sway_path, &wayland_path, Vec::new());
        let publisher = WindowSnapshotPublisher::new();
        let expectations =
            ["GET_WORKSPACES failed", "unexpected header", "unexpected header", "larger than", "cannot be read"];
        for expected in expectations {
            let snapshot = publisher.refresh(&tracker);
            assert!(snapshot.is_failed() && snapshot.windows().is_empty(), "{snapshot:?}");
            match snapshot.check_fresh(Instant::now(), Duration::from_secs(60)) {
                Err(WindowSourceUnavailable::Failed(reason)) => assert!(reason.contains(expected), "{reason}"),
                other => panic!("expected a failed reading for {expected}, got {other:?}"),
            }
        }
        let started = Instant::now();
        let mut slot = tracker.session.lock().unwrap();
        let mut stream = tracker.connect(Instant::now() + QUERY_TIMEOUT).unwrap();
        drop(slot.take());
        let silent = read(&mut stream, Instant::now() + Duration::from_millis(150)).unwrap_err();
        assert!(silent.contains("did not answer in time"), "{silent}");
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
        drop(slot);
        assert!(!publisher.refresh(&tracker).is_failed(), "the tracker reconnects after a failure");
        drop(tracker);
        server.join().unwrap();
    }

    #[test]
    fn the_tracker_refuses_a_missing_wayland_display() {
        let dir = tempfile::tempdir().unwrap();
        let (sway, wayland, sway_path, wayland_path) = pair(dir.path());
        drop(wayland);
        std::fs::remove_file(&wayland_path).unwrap();
        let tracker = SwayWindowTracker::new(&sway_path, &wayland_path, Vec::new());
        let error = tracker.query().unwrap_err();
        assert!(error.contains("cannot connect to the Wayland display"), "{error}");
        assert!(!error.contains(&wayland_path.display().to_string()), "{error}");
        assert!(!error.contains(&sway_path.display().to_string()), "{error}");
        drop(sway);
    }

    #[test]
    fn sway_json_and_mismatch_errors_omit_payload_values() {
        let dir = tempfile::tempdir().unwrap();
        let (sway, _wayland, sway_path, wayland_path) = pair(dir.path());
        let bad_tree = json!({
            "id": 1,
            "type": "synthetic-private-node-kind",
            "rect": rect_json(OUTPUT),
        });
        let server = serve(sway, vec![vec![Reply::Json(GET_WORKSPACES, json!([])), Reply::Json(GET_TREE, bad_tree)]]);
        let tracker = SwayWindowTracker::new(&sway_path, &wayland_path, Vec::new());
        let error = tracker.query().unwrap_err();
        assert_eq!(error, "sway IPC GET_TREE reply cannot be read: unexpected JSON shape");
        assert!(!error.contains("synthetic-private-node-kind"), "{error}");
        drop(tracker);
        server.join().unwrap();
    }

    #[test]
    fn peer_credentials_name_the_listening_process() {
        let dir = tempfile::tempdir().unwrap();
        let (sway, _wayland, sway_path, _) = pair(dir.path());
        let stream = connect(&sway_path, Instant::now() + QUERY_TIMEOUT).unwrap();
        assert_eq!(peer_pid(stream.as_fd()).unwrap(), std::process::id());
        drop(sway);
    }
}
