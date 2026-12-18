use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::cookie::Cookie;
use x11rb::errors::{ConnectionError, ReplyError};
use x11rb::protocol::xproto::{
    self, Atom, AtomEnum, GetGeometryReply, GetPropertyReply, GetWindowAttributesReply, MapState,
    TranslateCoordinatesReply, Window, WindowClass,
};
use x11rb::protocol::{ErrorKind, Event};
use x11rb::rust_connection::RustConnection;
use x11rb::x11_utils::TryParse;

use super::{
    FrameExtents, ShownWorkspace, WindowId, WindowInfo, WindowQuery, WindowRect, WindowTracker,
    WindowTrackingCapability, WindowType, executable_name, io_error_class, is_auth_prompt_window,
    is_notification_window, is_own_process,
};
use crate::display::DisplayInfo;
use crate::display::x11::{
    DeadlineStream, SharedDeadline, X11DisplayQueryError, connect_x11_typed, query_displays_typed,
};

const QUERY_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_SEARCHED_WINDOWS: usize = 8192;
const TEXT_WORDS: u32 = 4096;
const LIST_WORDS: u32 = 1024;
const ALL_DESKTOPS: u32 = u32::MAX;
const ESCAPE: u8 = 0x1b;
const NORMAL_STATE: u32 = 1;
const ICONIC_STATE: u32 = 3;

macro_rules! atoms {
    ($($name:ident,)*) => {
        #[allow(non_snake_case)]
        #[derive(Clone, Copy, Debug)]
        struct Atoms {
            $($name: Atom,)*
        }

        impl Atoms {
            /// Interns every atom and `also`, and reads every reply before it reports a failure, so no
            /// error is left in the connection's event queue.
            fn intern<C: Connection>(conn: &C, also: &[u8]) -> Result<(Self, Atom), String> {
                let names = [$(stringify!($name).as_bytes(),)* also];
                let cookies = names.map(|name| xproto::intern_atom(conn, false, name).map_err(sent("InternAtom")));
                let replies =
                    cookies.map(|cookie| cookie?.reply().map(|reply| reply.atom).map_err(failed("InternAtom")));
                let mut atoms = replies.into_iter().collect::<Result<Vec<_>, _>>()?.into_iter();
                let mut next = || atoms.next().expect("one reply per name");
                Ok((Self { $($name: next(),)* }, next()))
            }
        }
    };
}

atoms! {
    UTF8_STRING,
    COMPOUND_TEXT,
    WM_STATE,
    _NET_SUPPORTED,
    _NET_SUPPORTING_WM_CHECK,
    _NET_ACTIVE_WINDOW,
    _NET_CURRENT_DESKTOP,
    _NET_DESKTOP_NAMES,
    _NET_WM_NAME,
    _NET_WM_PID,
    _NET_WM_DESKTOP,
    _NET_WM_STATE,
    _NET_WM_STATE_HIDDEN,
    _NET_FRAME_EXTENTS,
    _NET_WM_WINDOW_TYPE,
    _NET_WM_WINDOW_TYPE_NORMAL,
    _NET_WM_WINDOW_TYPE_DIALOG,
    _NET_WM_WINDOW_TYPE_UTILITY,
    _NET_WM_WINDOW_TYPE_TOOLBAR,
    _NET_WM_WINDOW_TYPE_SPLASH,
    _NET_WM_WINDOW_TYPE_DOCK,
    _NET_WM_WINDOW_TYPE_DESKTOP,
    _NET_WM_WINDOW_TYPE_MENU,
    _NET_WM_WINDOW_TYPE_POPUP_MENU,
    _NET_WM_WINDOW_TYPE_DROPDOWN_MENU,
    _NET_WM_WINDOW_TYPE_COMBO,
    _NET_WM_WINDOW_TYPE_TOOLTIP,
    _NET_WM_WINDOW_TYPE_DND,
    _NET_WM_WINDOW_TYPE_NOTIFICATION,
}

impl Atoms {
    fn window_types(&self) -> [(Atom, &'static str); 14] {
        [
            (self._NET_WM_WINDOW_TYPE_NORMAL, "_NET_WM_WINDOW_TYPE_NORMAL"),
            (self._NET_WM_WINDOW_TYPE_DIALOG, "_NET_WM_WINDOW_TYPE_DIALOG"),
            (self._NET_WM_WINDOW_TYPE_UTILITY, "_NET_WM_WINDOW_TYPE_UTILITY"),
            (self._NET_WM_WINDOW_TYPE_TOOLBAR, "_NET_WM_WINDOW_TYPE_TOOLBAR"),
            (self._NET_WM_WINDOW_TYPE_SPLASH, "_NET_WM_WINDOW_TYPE_SPLASH"),
            (self._NET_WM_WINDOW_TYPE_DOCK, "_NET_WM_WINDOW_TYPE_DOCK"),
            (self._NET_WM_WINDOW_TYPE_DESKTOP, "_NET_WM_WINDOW_TYPE_DESKTOP"),
            (self._NET_WM_WINDOW_TYPE_MENU, "_NET_WM_WINDOW_TYPE_MENU"),
            (self._NET_WM_WINDOW_TYPE_POPUP_MENU, "_NET_WM_WINDOW_TYPE_POPUP_MENU"),
            (self._NET_WM_WINDOW_TYPE_DROPDOWN_MENU, "_NET_WM_WINDOW_TYPE_DROPDOWN_MENU"),
            (self._NET_WM_WINDOW_TYPE_COMBO, "_NET_WM_WINDOW_TYPE_COMBO"),
            (self._NET_WM_WINDOW_TYPE_TOOLTIP, "_NET_WM_WINDOW_TYPE_TOOLTIP"),
            (self._NET_WM_WINDOW_TYPE_DND, "_NET_WM_WINDOW_TYPE_DND"),
            (self._NET_WM_WINDOW_TYPE_NOTIFICATION, "_NET_WM_WINDOW_TYPE_NOTIFICATION"),
        ]
    }
}

/// Reads the X11 window stack. Stacking and geometry come from the server's window tree, identity
/// and focus from ICCCM and EWMH properties. `read` issues only queries, so a caller that holds
/// `GrabServer` on the same connection reads the windows atomically with its image.
pub(crate) struct X11WindowReader {
    root: Window,
    atoms: Atoms,
    wm_selection: Atom,
    hostname: Option<String>,
}

impl X11WindowReader {
    pub(crate) fn new<C: Connection>(conn: &C, screen_num: usize) -> Result<Self, String> {
        let root = conn
            .setup()
            .roots
            .get(screen_num)
            .map(|screen| screen.root)
            .ok_or_else(|| "X11 screen does not exist".to_owned())?;
        let (atoms, wm_selection) = Atoms::intern(conn, format!("WM_S{screen_num}").as_bytes())?;
        Ok(Self { root, atoms, wm_selection, hostname: hostname() })
    }

    pub(crate) fn read<C: Connection>(&self, conn: &C, displays: &[DisplayInfo]) -> Result<WindowQuery, String> {
        Ok(self.read_with_frames(conn, displays)?.0)
    }

    pub(crate) fn read_with_frames<C: Connection>(
        &self,
        conn: &C,
        displays: &[DisplayInfo],
    ) -> Result<(WindowQuery, BTreeMap<WindowId, Window>), String> {
        let taken_at = Instant::now();
        let (root, children, managed) = self.read_root(conn)?;
        let candidates = self.read_top_levels(conn, &children)?;
        let is_frame = |candidate: &Candidate| managed && !candidate.override_redirect && candidate.wm_state.is_none();
        let frames: Vec<Window> = candidates.iter().filter(|c| is_frame(c)).map(|c| c.id).collect();
        let mut nested = self.find_clients(conn, &frames)?.into_iter();
        let mut requests = Vec::new();
        for (top_level, candidate) in candidates.iter().enumerate() {
            let clients = if is_frame(candidate) { nested.next().unwrap_or_default() } else { Vec::new() };
            if clients.is_empty() {
                if candidate.viewable || (!candidate.override_redirect && managed_state(candidate.wm_state)) {
                    requests.push(self.request_client(conn, top_level, candidate.id, false)?);
                }
            } else {
                for window in clients {
                    requests.push(self.request_client(conn, top_level, window, true)?);
                }
            }
        }
        let mut top_levels: Vec<TopLevel> = candidates
            .iter()
            .map(|candidate| TopLevel {
                id: candidate.id,
                viewable: candidate.viewable,
                override_redirect: candidate.override_redirect,
                outer: candidate.outer,
                clients: Vec::new(),
            })
            .collect();
        let clients: Vec<_> = requests
            .into_iter()
            .map(|request| {
                let top_level = request.top_level;
                (top_level, self.collect_client(request, &candidates[top_level]))
            })
            .collect();
        for (top_level, client) in clients {
            let candidate = &candidates[top_level];
            if let Some(client) = client?
                && (candidate.viewable || managed_state(client.wm_state))
            {
                top_levels[top_level].clients.push(client);
            }
        }
        top_levels.retain(|top_level| !top_level.clients.is_empty());
        let mut frame_by_client = BTreeMap::new();
        for top_level in &top_levels {
            for client in &top_level.clients {
                frame_by_client.insert(WindowId(u64::from(client.id)), top_level.id);
            }
        }
        Ok((assemble(&root, &top_levels, displays, taken_at), frame_by_client))
    }

    fn read_root<C: Connection>(&self, conn: &C) -> Result<(RootState, Vec<Window>, bool), String> {
        let atoms = &self.atoms;
        let tree = xproto::query_tree(conn, self.root).map_err(sent("QueryTree"))?;
        let geometry = xproto::get_geometry(conn, self.root).map_err(sent("GetGeometry"))?;
        let owner = xproto::get_selection_owner(conn, self.wm_selection).map_err(sent("GetSelectionOwner"))?;
        let check = property(conn, self.root, atoms._NET_SUPPORTING_WM_CHECK, AtomEnum::WINDOW, 1)?;
        let supported = property(conn, self.root, atoms._NET_SUPPORTED, AtomEnum::ATOM, LIST_WORDS)?;
        let active = property(conn, self.root, atoms._NET_ACTIVE_WINDOW, AtomEnum::WINDOW, 1)?;
        let desktop = property(conn, self.root, atoms._NET_CURRENT_DESKTOP, AtomEnum::CARDINAL, 1)?;
        let names = property(conn, self.root, atoms._NET_DESKTOP_NAMES, atoms.UTF8_STRING, TEXT_WORDS)?;

        let children = required(tree, "QueryTree");
        let geometry = required(geometry, "GetGeometry");
        let owner = required(owner, "GetSelectionOwner");
        let [check, supported, active, desktop, names] =
            [check, supported, active, desktop, names].map(|cookie| required(cookie, "GetProperty"));

        let children = children?.children;
        let geometry = geometry?;
        let managed = owner?.owner != x11rb::NONE;
        let check = first_u32(&check?).filter(|&window| window != x11rb::NONE);
        let supported = supported?;
        let active = first_u32(&active?).filter(|&window| window != x11rb::NONE);
        let desktop = first_u32(&desktop?);
        let names = names?;

        let ewmh = match check {
            Some(window) => {
                let echo = property(conn, window, atoms._NET_SUPPORTING_WM_CHECK, AtomEnum::WINDOW, 1)?;
                optional(echo, "GetProperty")?.and_then(|reply| first_u32(&reply)) == Some(window)
            }
            None => false,
        };
        let root = RootState {
            ewmh,
            tracks_focus: ewmh && atoms_of(&supported).any(|atom| atom == atoms._NET_ACTIVE_WINDOW),
            active,
            current_desktop: desktop,
            desktop_names: text_list(&names),
            bounds: WindowRect::new(0, 0, u32::from(geometry.width), u32::from(geometry.height)),
        };
        Ok((root, children, managed))
    }

    fn read_top_levels<C: Connection>(&self, conn: &C, children: &[Window]) -> Result<Vec<Candidate>, String> {
        let mut cookies = Vec::with_capacity(children.len());
        for &window in children.iter().rev() {
            let attributes = xproto::get_window_attributes(conn, window).map_err(sent("GetWindowAttributes"))?;
            let geometry = xproto::get_geometry(conn, window).map_err(sent("GetGeometry"))?;
            let state = property(conn, window, self.atoms.WM_STATE, self.atoms.WM_STATE, 2)?;
            cookies.push((window, attributes, geometry, state));
        }
        let replies: Vec<_> = cookies
            .into_iter()
            .map(|(id, attributes, geometry, state)| {
                let attributes = optional(attributes, "GetWindowAttributes");
                let geometry = optional(geometry, "GetGeometry");
                (id, attributes, geometry, optional(state, "GetProperty"))
            })
            .collect();
        let mut candidates = Vec::with_capacity(replies.len());
        for (id, attributes, geometry, state) in replies {
            let (Some(attributes), Some(geometry), Some(state)) = (attributes?, geometry?, state?) else {
                continue;
            };
            if attributes.class == WindowClass::INPUT_ONLY {
                continue;
            }
            candidates.push(Candidate {
                id,
                viewable: attributes.map_state == MapState::VIEWABLE,
                override_redirect: attributes.override_redirect,
                outer: outer_rect(
                    i32::from(geometry.x),
                    i32::from(geometry.y),
                    geometry.width,
                    geometry.height,
                    geometry.border_width,
                ),
                wm_state: first_u32(&state),
            });
        }
        Ok(candidates)
    }

    /// Finds the client windows a window manager reparented into each frame, the descendants that
    /// carry `WM_STATE`, from the top of each frame's stack to the bottom.
    fn find_clients<C: Connection>(&self, conn: &C, frames: &[Window]) -> Result<Vec<Vec<Window>>, String> {
        let mut found: Vec<Vec<(Vec<usize>, Window)>> = vec![Vec::new(); frames.len()];
        let mut pending: Vec<(usize, Vec<usize>, Window)> =
            frames.iter().enumerate().map(|(frame, &window)| (frame, Vec::new(), window)).collect();
        let mut searched = 0usize;
        while !pending.is_empty() {
            let mut trees = Vec::with_capacity(pending.len());
            for (frame, path, window) in pending.drain(..) {
                trees.push((frame, path, xproto::query_tree(conn, window).map_err(sent("QueryTree"))?));
            }
            let trees: Vec<_> =
                trees.into_iter().map(|(frame, path, tree)| (frame, path, optional(tree, "QueryTree"))).collect();
            let mut found_trees = Vec::with_capacity(trees.len());
            for (frame, path, tree) in trees {
                if let Some(tree) = tree? {
                    found_trees.push((frame, path, tree));
                }
            }
            searched += found_trees.iter().map(|(_, _, tree)| tree.children.len()).sum::<usize>();
            if searched > MAX_SEARCHED_WINDOWS {
                return Err(format!("X11 window tree has more than {MAX_SEARCHED_WINDOWS} frame windows"));
            }
            let mut children = Vec::new();
            for (frame, path, tree) in found_trees {
                for (index, child) in tree.children.into_iter().enumerate() {
                    let state = property(conn, child, self.atoms.WM_STATE, self.atoms.WM_STATE, 2)?;
                    let mut path = path.clone();
                    path.push(index);
                    children.push((frame, path, child, state));
                }
            }
            let states: Vec<_> = children
                .into_iter()
                .map(|(frame, path, child, state)| (frame, path, child, optional(state, "GetProperty")))
                .collect();
            for (frame, path, child, state) in states {
                match state? {
                    Some(state) if state.value_len > 0 => found[frame].push((path, child)),
                    Some(_) => pending.push((frame, path, child)),
                    None => {}
                }
            }
        }
        Ok(found
            .into_iter()
            .map(|mut clients| {
                clients.sort_by(|a, b| b.0.cmp(&a.0));
                clients.into_iter().map(|(_, window)| window).collect()
            })
            .collect())
    }

    fn request_client<'c, C: Connection>(
        &self,
        conn: &'c C,
        top_level: usize,
        window: Window,
        nested: bool,
    ) -> Result<ClientCookies<'c, C>, String> {
        let atoms = &self.atoms;
        let nested = if nested {
            Some(NestedCookies {
                attributes: xproto::get_window_attributes(conn, window).map_err(sent("GetWindowAttributes"))?,
                geometry: xproto::get_geometry(conn, window).map_err(sent("GetGeometry"))?,
                origin: xproto::translate_coordinates(conn, window, self.root, 0, 0)
                    .map_err(sent("TranslateCoordinates"))?,
                state: property(conn, window, atoms.WM_STATE, atoms.WM_STATE, 2)?,
            })
        } else {
            None
        };
        let properties = [
            property(conn, window, AtomEnum::WM_CLASS, AtomEnum::ANY, 256)?,
            property(conn, window, atoms._NET_WM_NAME, atoms.UTF8_STRING, TEXT_WORDS)?,
            property(conn, window, AtomEnum::WM_NAME, AtomEnum::ANY, TEXT_WORDS)?,
            property(conn, window, atoms._NET_WM_PID, AtomEnum::CARDINAL, 1)?,
            property(conn, window, AtomEnum::WM_CLIENT_MACHINE, AtomEnum::ANY, 64)?,
            property(conn, window, atoms._NET_WM_WINDOW_TYPE, AtomEnum::ATOM, 32)?,
            property(conn, window, atoms._NET_WM_STATE, AtomEnum::ATOM, 32)?,
            property(conn, window, atoms._NET_WM_DESKTOP, AtomEnum::CARDINAL, 1)?,
            property(conn, window, atoms._NET_FRAME_EXTENTS, AtomEnum::CARDINAL, 4)?,
            property(conn, window, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, 1)?,
        ];
        Ok(ClientCookies { top_level, window, nested, properties })
    }

    fn collect_client<C: Connection>(
        &self,
        request: ClientCookies<'_, C>,
        top_level: &Candidate,
    ) -> Result<Option<Client>, String> {
        let window = request.window;
        let nested = request.nested.map(|nested| {
            let attributes = optional(nested.attributes, "GetWindowAttributes");
            let geometry = optional(nested.geometry, "GetGeometry");
            let origin = optional(nested.origin, "TranslateCoordinates");
            (attributes, geometry, origin, optional(nested.state, "GetProperty"))
        });
        let replies: Vec<_> = request.properties.into_iter().map(|cookie| optional(cookie, "GetProperty")).collect();
        let place = match nested {
            None => Some((top_level.outer, top_level.viewable, top_level.wm_state)),
            Some((attributes, geometry, origin, state)) => match (attributes?, geometry?, origin?, state?) {
                (Some(attributes), Some(geometry), Some(origin), Some(state)) => {
                    let border = i32::from(geometry.border_width);
                    let rect = outer_rect(
                        i32::from(origin.dst_x) - border,
                        i32::from(origin.dst_y) - border,
                        geometry.width,
                        geometry.height,
                        geometry.border_width,
                    );
                    Some((rect, attributes.map_state == MapState::VIEWABLE, first_u32(&state)))
                }
                _ => None,
            },
        };
        let replies = replies.into_iter().collect::<Result<Vec<_>, _>>()?.into_iter().collect::<Option<Vec<_>>>();
        let (
            Some((rect, viewable, wm_state)),
            Some([class, net_name, name, pid, machine, types, state, desktop, extents, transient]),
        ) = (place, replies.and_then(|replies| <[GetPropertyReply; 10]>::try_from(replies).ok()))
        else {
            return Ok(None);
        };
        let atoms = &self.atoms;
        let (wm_instance, wm_class) = wm_class(&class);
        let pid = local_pid(first_u32(&pid), text(&machine).as_deref(), self.hostname.as_deref());
        let window_types = atoms.window_types();
        let type_names = atoms_of(&types)
            .filter_map(|atom| window_types.iter().find(|(known, _)| *known == atom).map(|(_, name)| *name));
        let props = ClientProps {
            wm_instance,
            wm_class,
            title: text(&net_name).or_else(|| text(&latin1_compound_text(name, atoms.COMPOUND_TEXT))),
            pid,
            executable: pid.and_then(executable_name),
            window_type: WindowType::from_ewmh_list(type_names),
            hidden: atoms_of(&state).any(|atom| atom == atoms._NET_WM_STATE_HIDDEN),
            desktop: first_u32(&desktop),
            frame_extents: frame_extents(&extents),
            transient_for: first_u32(&transient).filter(|&window| window != x11rb::NONE),
        };
        Ok(Some(Client { id: window, rect, viewable, wm_state, props }))
    }
}

struct ClientCookies<'c, C: RequestConnection> {
    top_level: usize,
    window: Window,
    nested: Option<NestedCookies<'c, C>>,
    properties: [Cookie<'c, C, GetPropertyReply>; 10],
}

struct NestedCookies<'c, C: RequestConnection> {
    attributes: Cookie<'c, C, GetWindowAttributesReply>,
    geometry: Cookie<'c, C, GetGeometryReply>,
    origin: Cookie<'c, C, TranslateCoordinatesReply>,
    state: Cookie<'c, C, GetPropertyReply>,
}

fn managed_state(state: Option<u32>) -> bool {
    matches!(state, Some(NORMAL_STATE | ICONIC_STATE))
}

/// A `WindowTracker` on its own X11 connection, which it opens on first use and again after a
/// failed query.
pub struct X11WindowTracker {
    display: Option<String>,
    session: Mutex<Option<Session>>,
}

struct Session {
    conn: RustConnection<DeadlineStream>,
    deadline: SharedDeadline,
    screen_num: usize,
    reader: X11WindowReader,
    warned_randr: bool,
    lifetimes: BTreeMap<WindowId, u64>,
}

impl Session {
    fn query(&mut self) -> Result<WindowQuery, String> {
        let mut fallback = None;
        let displays =
            query_displays_typed(&self.conn, self.screen_num, &mut fallback).map_err(|error| match error {
                X11DisplayQueryError::NoScreen => "X11 display query failed: no screen".to_owned(),
                X11DisplayQueryError::Connection(err) => {
                    format!("X11 display query failed: {}", connection_error_class(&err))
                }
            })?;
        if let Some(reason) = fallback.filter(|_| !std::mem::replace(&mut self.warned_randr, true)) {
            reason.warn();
        }
        let mut query = self.reader.read(&self.conn, &displays.displays)?;
        self.forget_destroyed()?;
        let changes = xproto::ChangeWindowAttributesAux::new().event_mask(xproto::EventMask::STRUCTURE_NOTIFY);
        let mut subscriptions = Vec::new();
        for window in &query.windows {
            if !self.lifetimes.contains_key(&window.id) {
                let cookie = xproto::change_window_attributes(&self.conn, window.id.0 as Window, &changes)
                    .map_err(sent("ChangeWindowAttributes"))?;
                subscriptions.push((window.id, cookie));
            }
        }
        let reread = !subscriptions.is_empty();
        for (id, cookie) in subscriptions {
            match cookie.check() {
                Ok(()) => {
                    self.lifetimes.insert(id, super::WindowSnapshot::next_instance());
                }
                Err(ReplyError::X11Error(error)) if error.error_kind == ErrorKind::Window => {}
                Err(error) => return Err(failed("ChangeWindowAttributes")(error)),
            }
        }
        if reread {
            query = self.reader.read(&self.conn, &displays.displays)?;
            self.forget_destroyed()?;
        }
        for window in &mut query.windows {
            window.lifetime =
                Some(self.lifetimes.get(&window.id).copied().unwrap_or_else(super::WindowSnapshot::next_instance));
        }
        Ok(query)
    }

    fn forget_destroyed(&mut self) -> Result<(), String> {
        while let Some(event) = self.conn.poll_for_event().map_err(sent("PollForEvent"))? {
            if let Event::DestroyNotify(event) = event {
                self.lifetimes.remove(&WindowId(u64::from(event.window)));
            }
        }
        Ok(())
    }
}

impl X11WindowTracker {
    /// A tracker for `display`, or for `$DISPLAY` when `None`.
    pub fn new(display: Option<&str>) -> Self {
        Self { display: display.map(str::to_owned), session: Mutex::new(None) }
    }

    fn connect(&self) -> Result<Session, String> {
        let deadline = Instant::now() + QUERY_TIMEOUT;
        let (conn, screen_num, deadline) = connect_x11_typed(self.display.as_deref(), deadline)
            .map_err(|error| error.window_tracking_reason(self.display.is_some()))?;
        let reader = X11WindowReader::new(&conn, screen_num)?;
        Ok(Session { conn, deadline, screen_num, reader, warned_randr: false, lifetimes: BTreeMap::new() })
    }
}

impl WindowTracker for X11WindowTracker {
    fn source(&self) -> Option<super::WindowSource> {
        Some(super::WindowSource::X11)
    }

    fn capability(&self) -> WindowTrackingCapability {
        WindowTrackingCapability::Full
    }

    fn query(&self) -> Result<WindowQuery, String> {
        let mut slot = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        let mut session = match slot.take() {
            Some(session) => session,
            None => self.connect()?,
        };
        session.deadline.set(Instant::now() + QUERY_TIMEOUT);
        let query = session.query()?;
        *slot = Some(session);
        Ok(query)
    }
}

impl std::fmt::Debug for X11WindowTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("X11WindowTracker").field("display", &self.display).finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Default)]
struct RootState {
    ewmh: bool,
    tracks_focus: bool,
    active: Option<Window>,
    current_desktop: Option<u32>,
    desktop_names: Vec<String>,
    bounds: WindowRect,
}

#[derive(Debug, Clone, Copy)]
struct Candidate {
    id: Window,
    viewable: bool,
    override_redirect: bool,
    outer: WindowRect,
    wm_state: Option<u32>,
}

#[derive(Debug, Clone, Default)]
struct TopLevel {
    id: Window,
    viewable: bool,
    override_redirect: bool,
    outer: WindowRect,
    clients: Vec<Client>,
}

#[derive(Debug, Clone, Default)]
struct Client {
    id: Window,
    rect: WindowRect,
    viewable: bool,
    wm_state: Option<u32>,
    props: ClientProps,
}

#[derive(Debug, Clone, Default)]
struct ClientProps {
    wm_instance: Option<String>,
    wm_class: Option<String>,
    title: Option<String>,
    pid: Option<u32>,
    executable: Option<String>,
    window_type: WindowType,
    hidden: bool,
    desktop: Option<u32>,
    frame_extents: FrameExtents,
    transient_for: Option<Window>,
}

/// Builds the query from top-levels listed from the top of the stack to the bottom.
fn assemble(root: &RootState, top_levels: &[TopLevel], displays: &[DisplayInfo], taken_at: Instant) -> WindowQuery {
    let mut windows = Vec::new();
    for top_level in top_levels {
        let sole = top_level.clients.len() == 1;
        for client in &top_level.clients {
            let props = &client.props;
            let mut bounds = client.rect.with_frame_extents(props.frame_extents);
            if sole {
                bounds = bounds.union(&top_level.outer);
            }
            let is_visible = if sole { top_level.viewable } else { client.viewable };
            let mut window = WindowInfo {
                id: WindowId(u64::from(client.id)),
                wm_class: props.wm_class.clone(),
                wm_instance: props.wm_instance.clone(),
                executable: props.executable.clone(),
                title: props.title.clone(),
                pid: props.pid,
                bounds,
                display: bounds.best_display(displays),
                z_index: u32::try_from(windows.len()).unwrap_or(u32::MAX),
                workspace: props
                    .desktop
                    .filter(|&desktop| root.ewmh && desktop != ALL_DESKTOPS)
                    .map(|desktop| desktop_name(desktop, &root.desktop_names)),
                window_type: props.window_type,
                transient_for: props.transient_for.map(|window| WindowId(u64::from(window))),
                is_focused: false,
                is_visible,
                is_minimized: !is_visible && (props.hidden || client.wm_state == Some(ICONIC_STATE)),
                is_opaque: false,
                is_override_redirect: top_level.override_redirect,
                is_self: is_own_process(props.pid),
                ..WindowInfo::default()
            };
            window.is_notification = is_notification_window(window.window_type, &window.identity());
            window.is_auth_prompt = is_auth_prompt_window(&window.identity());
            windows.push(window);
        }
    }
    let focus = root.active.map(|active| {
        top_levels
            .iter()
            .flat_map(|top_level| top_level.clients.iter().map(move |client| (top_level, client)))
            .position(|(top_level, client)| {
                client.id == active || (top_level.id == active && top_level.clients.len() == 1)
            })
    });
    let focus_known = root.tracks_focus && !matches!(focus, Some(None));
    if focus_known && let Some(Some(index)) = focus {
        windows[index].is_focused = true;
    }
    let shown_workspaces = root
        .current_desktop
        .filter(|&desktop| root.ewmh && desktop != ALL_DESKTOPS)
        .map(|desktop| ShownWorkspace { name: desktop_name(desktop, &root.desktop_names), bounds: root.bounds })
        .into_iter()
        .collect();
    WindowQuery {
        taken_at,
        capability: WindowTrackingCapability::Full,
        windows,
        shown_workspaces,
        focus_known,
        popups_known: true,
    }
}

fn desktop_name(desktop: u32, names: &[String]) -> String {
    names
        .get(desktop as usize)
        .filter(|name| !name.is_empty())
        .cloned()
        .unwrap_or_else(|| (u64::from(desktop) + 1).to_string())
}

fn outer_rect(x: i32, y: i32, width: u16, height: u16, border: u16) -> WindowRect {
    let border = 2 * u32::from(border);
    WindowRect::new(x, y, u32::from(width) + border, u32::from(height) + border)
}

fn property<'c, C: RequestConnection>(
    conn: &'c C,
    window: Window,
    property: impl Into<Atom>,
    type_: impl Into<Atom>,
    words: u32,
) -> Result<Cookie<'c, C, GetPropertyReply>, String> {
    xproto::get_property(conn, false, window, property, type_, 0, words).map_err(sent("GetProperty"))
}

fn required<C: RequestConnection, R: TryParse>(cookie: Cookie<'_, C, R>, request: &'static str) -> Result<R, String> {
    cookie.reply().map_err(failed(request))
}

/// A window can vanish between two requests when no grab holds the server; its replies then fail
/// with `BadWindow` or `BadDrawable`, and the window is skipped. Any other failure fails the query.
fn optional<C: RequestConnection, R: TryParse>(
    cookie: Cookie<'_, C, R>,
    request: &'static str,
) -> Result<Option<R>, String> {
    match cookie.reply() {
        Ok(reply) => Ok(Some(reply)),
        Err(ReplyError::X11Error(error)) if matches!(error.error_kind, ErrorKind::Window | ErrorKind::Drawable) => {
            Ok(None)
        }
        Err(error) => Err(failed(request)(error)),
    }
}

fn connection_error_class(error: &ConnectionError) -> &'static str {
    match error {
        ConnectionError::IoError(err) => io_error_class(err.kind()),
        ConnectionError::UnknownError => "unknown connection error",
        ConnectionError::UnsupportedExtension => "unsupported extension",
        ConnectionError::MaximumRequestLengthExceeded => "request too large",
        ConnectionError::FdPassingFailed => "fd passing failed",
        ConnectionError::ParseError(_) => "protocol parse error",
        ConnectionError::InsufficientMemory => "insufficient memory",
        _ => "connection error",
    }
}

fn reply_error_class(error: &ReplyError) -> String {
    match error {
        ReplyError::ConnectionError(err) => connection_error_class(err).to_owned(),
        ReplyError::X11Error(err) => format!("X11 protocol error ({:?})", err.error_kind),
    }
}

fn sent(request: &'static str) -> impl FnOnce(ConnectionError) -> String {
    move |error| format!("X11 {request} could not be sent: {}", connection_error_class(&error))
}

fn failed(request: &'static str) -> impl FnOnce(ReplyError) -> String {
    move |error| format!("X11 {request} failed: {}", reply_error_class(&error))
}

fn first_u32(reply: &GetPropertyReply) -> Option<u32> {
    reply.value32()?.next()
}

fn atoms_of(reply: &GetPropertyReply) -> impl Iterator<Item = Atom> + '_ {
    reply.value32().into_iter().flatten()
}

fn decode(reply: &GetPropertyReply, bytes: &[u8]) -> String {
    if reply.type_ == Atom::from(AtomEnum::STRING) {
        bytes.iter().map(|&byte| char::from(byte)).collect()
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// ICCCM compound text that switches no character set is ISO 8859-1, which `decode` reads for
/// `STRING`.
fn latin1_compound_text(mut reply: GetPropertyReply, compound_text: Atom) -> GetPropertyReply {
    if reply.type_ == compound_text && !reply.value.contains(&ESCAPE) {
        reply.type_ = AtomEnum::STRING.into();
    }
    reply
}

fn text(reply: &GetPropertyReply) -> Option<String> {
    if reply.format != 8 {
        return None;
    }
    let bytes = reply.value.split(|&byte| byte == 0).next().unwrap_or_default();
    (!bytes.is_empty()).then(|| decode(reply, bytes))
}

fn text_list(reply: &GetPropertyReply) -> Vec<String> {
    if reply.format != 8 {
        return Vec::new();
    }
    let value = reply.value.strip_suffix(&[0]).unwrap_or(&reply.value);
    if value.is_empty() {
        return Vec::new();
    }
    value.split(|&byte| byte == 0).map(|item| decode(reply, item)).collect()
}

fn wm_class(reply: &GetPropertyReply) -> (Option<String>, Option<String>) {
    let mut names = text_list(reply).into_iter().map(|name| Some(name).filter(|name| !name.is_empty()));
    (names.next().flatten(), names.next().flatten())
}

fn frame_extents(reply: &GetPropertyReply) -> FrameExtents {
    match reply.value32().map(Iterator::collect::<Vec<_>>).as_deref() {
        Some(&[left, right, top, bottom]) => FrameExtents { left, right, top, bottom },
        _ => FrameExtents::default(),
    }
}

/// `_NET_WM_PID` is a process on the machine named by `WM_CLIENT_MACHINE`, so it counts only when
/// that machine is this one, or when the client does not say.
fn local_pid(pid: Option<u32>, machine: Option<&str>, hostname: Option<&str>) -> Option<u32> {
    let pid = pid.filter(|&pid| pid != 0)?;
    match machine {
        None => Some(pid),
        Some(machine) => hostname.is_some_and(|host| host.eq_ignore_ascii_case(machine)).then_some(pid),
    }
}

fn hostname() -> Option<String> {
    let mut buffer = [0u8; 256];
    // SAFETY: gethostname writes at most buffer.len() bytes into the local buffer.
    if unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } != 0 {
        return None;
    }
    let end = buffer.iter().position(|&byte| byte == 0).unwrap_or(buffer.len());
    std::str::from_utf8(&buffer[..end]).ok().filter(|name| !name.is_empty()).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::thread;

    use x11rb::x11_utils::Serialize;

    use super::*;
    use crate::display::x11::connect_x11_unix_stream;
    use crate::window_tracking::{WindowSnapshot, WindowSnapshotPublisher, WindowSourceUnavailable};

    const ROOT: Window = 0x100;

    fn bytes(format: u8, type_: impl Into<Atom>, value: &[u8]) -> GetPropertyReply {
        let unit = u32::from(format / 8).max(1);
        GetPropertyReply {
            format,
            type_: type_.into(),
            value_len: value.len() as u32 / unit,
            value: value.to_vec(),
            ..GetPropertyReply::default()
        }
    }

    fn words(type_: impl Into<Atom>, values: &[u32]) -> GetPropertyReply {
        let value: Vec<u8> = values.iter().flat_map(|value| value.to_ne_bytes()).collect();
        bytes(32, type_, &value)
    }

    const UTF8: Atom = 0x200;
    const COMPOUND: Atom = 0x201;

    #[test]
    fn text_properties_decode_by_their_type() {
        assert_eq!(text(&bytes(8, AtomEnum::STRING, b"caf\xe9")).as_deref(), Some("café"));
        assert_eq!(text(&bytes(8, UTF8, "café".as_bytes())).as_deref(), Some("café"));
        assert_eq!(text(&bytes(8, UTF8, b"title\0junk")).as_deref(), Some("title"));
        let compound = |value: &[u8]| text(&latin1_compound_text(bytes(8, COMPOUND, value), COMPOUND));
        assert_eq!(compound(b"caf\xe9").as_deref(), Some("café"));
        assert_eq!(compound(b"Bank \x1b%Gcaf\xc3\xa9\x1b%@").as_deref(), Some("Bank \u{1b}%Gcafé\u{1b}%@"));
        assert_eq!(text(&bytes(8, UTF8, b"")), None);
        assert_eq!(text(&bytes(0, AtomEnum::NONE, b"")), None);
        assert_eq!(text(&words(AtomEnum::CARDINAL, &[65])), None);

        assert_eq!(
            wm_class(&bytes(8, AtomEnum::STRING, b"xterm\0XTerm\0")),
            (Some("xterm".into()), Some("XTerm".into()))
        );
        assert_eq!(wm_class(&bytes(8, AtomEnum::STRING, b"\0Only\0")), (None, Some("Only".into())));
        assert_eq!(wm_class(&bytes(8, AtomEnum::STRING, b"solo")), (Some("solo".into()), None));
        assert_eq!(wm_class(&bytes(0, AtomEnum::NONE, b"")), (None, None));

        assert_eq!(text_list(&bytes(8, UTF8, b"one\0two\0\0four\0")), ["one", "two", "", "four"]);
        assert!(text_list(&bytes(8, UTF8, b"\0")).is_empty());
    }

    #[test]
    fn cardinal_and_atom_properties_parse() {
        assert_eq!(first_u32(&words(AtomEnum::CARDINAL, &[4242, 7])), Some(4242));
        assert_eq!(first_u32(&bytes(0, AtomEnum::NONE, b"")), None);
        assert_eq!(first_u32(&bytes(8, AtomEnum::STRING, b"1234")), None);
        assert_eq!(
            frame_extents(&words(AtomEnum::CARDINAL, &[2, 3, 28, 4])),
            FrameExtents { left: 2, right: 3, top: 28, bottom: 4 }
        );
        assert_eq!(frame_extents(&words(AtomEnum::CARDINAL, &[2, 3])), FrameExtents::default());
        assert_eq!(frame_extents(&bytes(0, AtomEnum::NONE, b"")), FrameExtents::default());
        assert_eq!(atoms_of(&words(AtomEnum::ATOM, &[11, 12])).collect::<Vec<_>>(), [11, 12]);
        assert_eq!(atoms_of(&bytes(0, AtomEnum::NONE, b"")).count(), 0);
        assert_eq!(outer_rect(-5, 10, 100, 50, 2), WindowRect::new(-5, 10, 104, 54));
        assert_eq!(desktop_name(1, &["work".into(), "mail".into()]), "mail");
        assert_eq!(desktop_name(1, &["work".into(), String::new()]), "2");
        assert_eq!(desktop_name(4, &[]), "5");
    }

    #[test]
    fn pids_count_only_on_this_machine() {
        assert_eq!(local_pid(Some(10), None, Some("box")), Some(10));
        assert_eq!(local_pid(Some(10), Some("BOX"), Some("box")), Some(10));
        assert_eq!(local_pid(Some(10), Some("elsewhere"), Some("box")), None);
        assert_eq!(local_pid(Some(10), Some("box"), None), None);
        assert_eq!(local_pid(Some(0), None, Some("box")), None);
        assert_eq!(local_pid(None, None, Some("box")), None);

        let own = std::env::current_exe().unwrap();
        assert_eq!(executable_name(std::process::id()).as_deref(), own.file_name().and_then(|name| name.to_str()));
        assert_eq!(executable_name(u32::MAX), None);
    }

    fn display(id: u32, x: i32) -> DisplayInfo {
        DisplayInfo {
            id,
            name: format!("OUT-{id}"),
            x,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary: id == 1,
        }
    }

    fn client(id: Window, rect: WindowRect, props: ClientProps) -> Client {
        Client { id, rect, viewable: true, wm_state: Some(NORMAL_STATE), props }
    }

    fn top_level(id: Window, viewable: bool, outer: WindowRect, clients: Vec<Client>) -> TopLevel {
        TopLevel { id, viewable, override_redirect: false, outer, clients }
    }

    fn named(class: &str, desktop: Option<u32>) -> ClientProps {
        ClientProps {
            wm_instance: Some(class.to_lowercase()),
            wm_class: Some(class.into()),
            title: Some(format!("{class} window")),
            desktop,
            ..ClientProps::default()
        }
    }

    fn root(active: Option<Window>) -> RootState {
        RootState {
            ewmh: true,
            tracks_focus: true,
            active,
            current_desktop: Some(1),
            desktop_names: vec!["one".into(), String::new()],
            bounds: WindowRect::new(0, 0, 3840, 1080),
        }
    }

    fn desktop() -> Vec<TopLevel> {
        let popup = Client {
            props: ClientProps { pid: Some(77), window_type: WindowType::PopupMenu, ..ClientProps::default() },
            wm_state: None,
            ..client(0xc01, WindowRect::new(300, 200, 120, 80), ClientProps::default())
        };
        let shell = client(
            0xa02,
            WindowRect::new(102, 78, 640, 480),
            ClientProps {
                pid: Some(77),
                executable: Some("xterm".into()),
                frame_extents: FrameExtents { left: 2, right: 3, top: 28, bottom: 4 },
                ..named("XTerm", Some(1))
            },
        );
        let vault = Client {
            wm_state: Some(ICONIC_STATE),
            viewable: false,
            ..client(0xe01, WindowRect::new(2000, 0, 400, 300), ClientProps { hidden: true, ..named("Vault", Some(0)) })
        };
        let bubble = client(
            0x1001,
            WindowRect::new(3500, 10, 300, 80),
            ClientProps { window_type: WindowType::Notification, ..named("Bubble", Some(ALL_DESKTOPS)) },
        );
        let prompt = client(
            0x1101,
            WindowRect::new(500, 300, 300, 120),
            ClientProps {
                pid: Some(std::process::id()),
                executable: Some("pinentry-gtk-2".into()),
                hidden: true,
                ..named("Pinentry", Some(1))
            },
        );
        let left = client(0x2001, WindowRect::new(0, 620, 400, 380), named("Left", Some(1)));
        let right =
            Client { viewable: false, ..client(0x2002, WindowRect::new(400, 620, 400, 380), named("Right", Some(1))) };
        vec![
            TopLevel {
                override_redirect: true,
                ..top_level(0xc01, true, WindowRect::new(300, 200, 120, 80), vec![popup])
            },
            top_level(0x801, true, WindowRect::new(100, 50, 645, 520), vec![shell]),
            top_level(0x901, false, WindowRect::new(1998, -28, 405, 332), vec![vault]),
            top_level(0x1001, true, WindowRect::new(3500, 10, 300, 80), vec![bubble]),
            top_level(0x1100, true, WindowRect::new(500, 300, 300, 120), vec![prompt]),
            top_level(0x2000, true, WindowRect::new(0, 600, 800, 400), vec![left, right]),
        ]
    }

    #[test]
    fn assembly_lists_windows_top_down_with_frame_inclusive_bounds() {
        let displays = [display(1, 0), display(2, 1920)];
        let query = assemble(&root(Some(0xa02)), &desktop(), &displays, Instant::now());
        assert_eq!(query.capability, WindowTrackingCapability::Full);
        assert!(query.focus_known);
        assert_eq!(
            query.shown_workspaces,
            [ShownWorkspace { name: "2".into(), bounds: WindowRect::new(0, 0, 3840, 1080) }]
        );
        let ids: Vec<(u64, u32)> = query.windows.iter().map(|window| (window.id.0, window.z_index)).collect();
        assert_eq!(ids, [(0xc01, 0), (0xa02, 1), (0xe01, 2), (0x1001, 3), (0x1101, 4), (0x2001, 5), (0x2002, 6)]);
        let [popup, shell, vault, bubble, prompt, left, right] = query.windows.as_slice() else { unreachable!() };

        assert!(popup.is_override_redirect && popup.is_popup() && popup.is_shown());
        assert_eq!(
            (popup.pid, popup.workspace.as_deref(), popup.bounds),
            (Some(77), None, WindowRect::new(300, 200, 120, 80))
        );

        assert_eq!(shell.bounds, WindowRect::new(100, 50, 645, 520));
        assert_eq!((shell.wm_class.as_deref(), shell.wm_instance.as_deref()), (Some("XTerm"), Some("xterm")));
        assert_eq!((shell.title.as_deref(), shell.executable.as_deref()), (Some("XTerm window"), Some("xterm")));
        assert_eq!((shell.display, shell.workspace.as_deref()), (Some(1), Some("2")));
        assert!(shell.is_focused && shell.is_shown() && !shell.is_override_redirect && !shell.is_opaque);

        assert!(!vault.is_visible && vault.is_minimized && !vault.is_focused);
        assert_eq!((vault.workspace.as_deref(), vault.display), (Some("one"), Some(2)));

        assert!(bubble.is_notification && bubble.workspace.is_none());
        assert_eq!(bubble.display, Some(2));

        assert!(prompt.is_auth_prompt && prompt.is_self);
        assert!(prompt.is_visible && !prompt.is_minimized, "a mapped window stays shown whatever the WM says");

        assert_eq!(left.bounds, WindowRect::new(0, 620, 400, 380));
        assert!(left.is_shown());
        assert!(!right.is_visible && !right.is_minimized);
        assert!(query.windows.iter().all(|window| !window.is_opaque && window.app_id.is_none()));

        let snapshot = WindowSnapshot::new(1, query).unwrap();
        assert_eq!(snapshot.focused().unwrap().map(|window| window.id.0), Some(0xa02));
        assert_eq!(snapshot.window_at(310, 210).unwrap().map(|window| window.id.0), Some(0xc01));
        assert_eq!(snapshot.window_at(101, 51).unwrap().map(|window| window.id.0), Some(0xa02));
    }

    #[test]
    fn focus_and_workspaces_need_an_ewmh_window_manager() {
        let displays = [display(1, 0)];
        let focused = |query: &WindowQuery| -> Vec<u64> {
            query.windows.iter().filter(|window| window.is_focused).map(|window| window.id.0).collect()
        };

        let bare = RootState { ewmh: false, tracks_focus: false, ..root(Some(0xa02)) };
        let query = assemble(&bare, &desktop(), &displays, Instant::now());
        assert!(!query.focus_known && focused(&query).is_empty());
        assert!(query.shown_workspaces.is_empty() && query.windows.iter().all(|window| window.workspace.is_none()));
        let snapshot = WindowSnapshot::new(1, query).unwrap();
        assert_eq!(snapshot.focused(), Err(WindowSourceUnavailable::FocusUnknown));

        let no_active_support = RootState { tracks_focus: false, ..root(Some(0xa02)) };
        let query = assemble(&no_active_support, &desktop(), &displays, Instant::now());
        assert!(!query.focus_known && focused(&query).is_empty());
        assert_eq!(query.windows[1].workspace.as_deref(), Some("2"));

        let query = assemble(&root(None), &desktop(), &displays, Instant::now());
        assert!(query.focus_known && focused(&query).is_empty());
        assert_eq!(WindowSnapshot::new(1, query).unwrap().focused(), Ok(None));

        let query = assemble(&root(Some(0xdead)), &desktop(), &displays, Instant::now());
        assert!(
            !query.focus_known && focused(&query).is_empty(),
            "an active window outside the reading is unknown focus"
        );

        let query = assemble(&root(Some(0x801)), &desktop(), &displays, Instant::now());
        assert_eq!(focused(&query), [0xa02], "a frame named as active stands for its client");
        let query = assemble(&root(Some(0x2000)), &desktop(), &displays, Instant::now());
        assert!(!query.focus_known, "a frame holding two clients does not say which one has focus");
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Mock {
        DestroyClient,
        CloseAfterAtoms,
        FailAfterAtoms,
        VanishThenFail,
        FailTwoAtoms,
    }

    fn mock_setup() -> Vec<u8> {
        let setup = xproto::Setup {
            status: 1,
            protocol_major_version: 11,
            resource_id_base: 0x0040_0000,
            resource_id_mask: 0x001f_ffff,
            maximum_request_length: u16::MAX,
            vendor: b"mock".to_vec(),
            roots: vec![xproto::Screen {
                root: ROOT,
                width_in_pixels: 1280,
                height_in_pixels: 720,
                root_depth: 24,
                ..xproto::Screen::default()
            }],
            ..xproto::Setup::default()
        };
        let mut bytes = setup.serialize();
        let extra_words = ((bytes.len() - 8) / 4) as u16;
        bytes[6..8].copy_from_slice(&extra_words.to_ne_bytes());
        bytes
    }

    fn mock_server(mode: Mock) -> (RustConnection<DeadlineStream>, SharedDeadline, thread::JoinHandle<()>) {
        let (client, mut server) = UnixStream::pair().unwrap();
        let handle = thread::spawn(move || {
            let mut header = [0u8; 12];
            if server.read_exact(&mut header).is_err() || server.write_all(&mock_setup()).is_err() {
                return;
            }
            let mut sequence = 0u16;
            let mut answered = 0;
            let mut interned = 0;
            loop {
                let mut request = [0u8; 4];
                if server.read_exact(&mut request).is_err() {
                    return;
                }
                let mut body =
                    vec![0u8; usize::from(u16::from_ne_bytes([request[2], request[3]])).saturating_sub(1) * 4];
                if server.read_exact(&mut body).is_err() {
                    return;
                }
                sequence = sequence.wrapping_add(1);
                let mut packet = [0u8; 32];
                packet[2..4].copy_from_slice(&sequence.to_ne_bytes());
                if mode == Mock::DestroyClient && sequence == 1 {
                    let mut event = packet;
                    event[0] = xproto::DESTROY_NOTIFY_EVENT;
                    event[4..8].copy_from_slice(&0x800u32.to_ne_bytes());
                    event[8..12].copy_from_slice(&0x800u32.to_ne_bytes());
                    server.write_all(&event).unwrap();
                }
                if request[0] == xproto::INTERN_ATOM_REQUEST && mode == Mock::FailTwoAtoms && interned < 2 {
                    interned += 1;
                    packet[1] = 11;
                    packet[10] = request[0];
                } else if request[0] == xproto::INTERN_ATOM_REQUEST {
                    packet[0] = 1;
                    packet[8..12].copy_from_slice(&(0x1000 + u32::from(sequence)).to_ne_bytes());
                } else if mode == Mock::CloseAfterAtoms {
                    return;
                } else {
                    answered += 1;
                    packet[1] = if mode == Mock::VanishThenFail && answered == 2 { 11 } else { 3 };
                    packet[4..8].copy_from_slice(&ROOT.to_ne_bytes());
                    packet[10] = request[0];
                }
                if server.write_all(&packet).is_err() {
                    return;
                }
            }
        });
        let (conn, deadline) = connect_x11_unix_stream(client, 0, Instant::now() + Duration::from_secs(2)).unwrap();
        (conn, deadline, handle)
    }

    #[test]
    fn destroy_notify_ends_the_client_lifetime_even_if_the_xid_is_reused() {
        let (conn, deadline, server) = mock_server(Mock::DestroyClient);
        let reader = X11WindowReader::new(&conn, 0).unwrap();
        let lifetimes = BTreeMap::from([(WindowId(0x800), 1), (WindowId(0x801), 2)]);
        let mut session = Session { conn, deadline, screen_num: 0, reader, warned_randr: false, lifetimes };
        session.forget_destroyed().unwrap();
        assert_eq!(session.lifetimes, BTreeMap::from([(WindowId(0x801), 2)]));
        drop(session);
        server.join().unwrap();
    }

    #[test]
    fn a_failed_tree_query_fails_the_reading() {
        let (conn, _deadline, server) = mock_server(Mock::FailAfterAtoms);
        let reader = X11WindowReader::new(&conn, 0).unwrap();
        assert_eq!(reader.root, ROOT);
        let error = reader.read(&conn, &[]).unwrap_err();
        assert!(error.contains("QueryTree"), "{error}");
        drop(conn);
        server.join().unwrap();
    }

    #[test]
    fn failed_atoms_fail_the_reader_and_leave_no_errors_queued() {
        let (conn, _deadline, server) = mock_server(Mock::FailTwoAtoms);
        let Err(error) = X11WindowReader::new(&conn, 0) else { panic!("a failed InternAtom must fail the reader") };
        assert!(error.contains("InternAtom"), "{error}");
        xproto::intern_atom(&conn, false, b"SYNC").unwrap().reply().unwrap();
        assert!(conn.poll_for_event().unwrap().is_none(), "unread errors land in the caller's event queue");
        drop(conn);
        server.join().unwrap();
    }

    #[test]
    fn a_failure_after_a_vanished_window_still_fails_the_reading() {
        let (conn, _deadline, server) = mock_server(Mock::VanishThenFail);
        let reader = X11WindowReader::new(&conn, 0).unwrap();
        let candidate = Candidate {
            id: 0x800,
            viewable: true,
            override_redirect: false,
            outer: WindowRect::new(0, 0, 10, 10),
            wm_state: None,
        };
        let request = reader.request_client(&conn, 0, candidate.id, false).unwrap();
        let error = reader.collect_client(request, &candidate).unwrap_err();
        assert!(error.contains("GetProperty"), "{error}");
        xproto::intern_atom(&conn, false, b"SYNC").unwrap().reply().unwrap();
        assert!(conn.poll_for_event().unwrap().is_none(), "unread errors land in the caller's event queue");
        drop(conn);
        server.join().unwrap();
    }

    #[test]
    fn malformed_display_and_unreachable_socket_reasons_omit_display_value() {
        let secret = "synthetic-private-display";
        let malformed = X11WindowTracker::new(Some(secret)).query().unwrap_err();
        assert_eq!(malformed, "X11 display name is malformed");
        assert!(!malformed.contains(secret), "{malformed}");

        let unreachable = X11WindowTracker::new(Some("unix/:4999")).query().unwrap_err();
        assert!(unreachable.contains("X11"), "{unreachable}");
        assert!(!unreachable.contains("unix/:4999"), "{unreachable}");
        assert!(!unreachable.contains("screen capture error"), "{unreachable}");
    }

    #[test]
    fn a_lost_connection_publishes_a_failed_snapshot_and_reconnects() {
        let (conn, deadline, server) = mock_server(Mock::CloseAfterAtoms);
        let reader = X11WindowReader::new(&conn, 0).unwrap();
        let session =
            Session { conn, deadline, screen_num: 0, reader, warned_randr: false, lifetimes: BTreeMap::new() };
        let tracker = X11WindowTracker { display: Some("unix/:4999".into()), session: Mutex::new(Some(session)) };
        let publisher = WindowSnapshotPublisher::new();

        let lost = publisher.refresh(&tracker);
        assert!(lost.is_failed() && lost.windows().is_empty(), "{lost:?}");
        assert!(tracker.session.lock().unwrap().is_none());
        server.join().unwrap();

        let unreachable = publisher.refresh(&tracker);
        assert!(unreachable.is_failed() && unreachable.windows().is_empty());
        assert_eq!(unreachable.serial(), lost.serial() + 1);
        assert!(
            matches!(unreachable.capability(), WindowTrackingCapability::Unavailable { reason } if reason.contains("X11"))
        );
    }
}
