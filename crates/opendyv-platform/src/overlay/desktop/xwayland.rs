use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use wayland_client::backend::WaylandError;
use wayland_client::protocol::{
    wl_callback::{self, WlCallback},
    wl_output::{self, WlOutput},
    wl_registry::{self, WlRegistry},
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};

use super::wayland::{dispatch, dispatch_ready};
use super::x11::{self, X11Surface};
use super::{AnnotationCapability, Rect, Sheet, Surface};
use crate::display::{DisplayInfo, NoXwaylandOutput, OutputRect, connect_xwayland, xwayland_output_on};

pub(super) const BACKEND: &str = "xwayland";
const SETUP_TIMEOUT: Duration = Duration::from_secs(3);
/// XWayland follows the compositor's outputs through its own Wayland connection, so RandR can
/// trail a change for a moment: the output is checked again only once this has passed since the
/// first change was seen.
const SETTLE: Duration = Duration::from_millis(200);
/// How long the window waits hidden for XWayland and the compositor to agree again on where the
/// shared display is before it closes.
const GIVE_UP: Duration = Duration::from_secs(2);
const NO_ANSWER: &str = "cannot read XWayland's outputs";
const NO_WATCH: &str = "cannot watch the compositor's outputs";
const LOST_OUTPUT: &str = "XWayland no longer shows the shared display where it was";

fn cannot_stand_in(no_layer_shell: &str, reason: impl std::fmt::Display) -> String {
    format!("{no_layer_shell}, and XWayland cannot stand in: {reason}")
}

/// What `XwaylandSurface::open` would find for `display`, read without opening a window. A failed
/// read keeps only a fixed reason, since connection errors can quote `$DISPLAY`.
pub(super) fn capability(
    no_layer_shell: &str,
    display: Option<&DisplayInfo>,
    deadline: Instant,
) -> AnnotationCapability {
    let unavailable = |reason: &dyn std::fmt::Display| AnnotationCapability::Unavailable {
        reason: cannot_stand_in(no_layer_shell, reason),
    };
    if let Err(reason) = crate::display::xwayland_session() {
        return unavailable(&reason);
    }
    let Some(display) = display else { return unavailable(&"no display was found") };
    let Ok(wayland) = crate::display::connect_wayland_display(deadline) else { return super::unknown(NO_ANSWER) };
    let (conn, screen_num) = match connect_xwayland(&wayland, deadline) {
        Ok(connected) => connected,
        Err(NoXwaylandOutput::Query(_)) => return super::unknown(NO_ANSWER),
        Err(reason) => return unavailable(&reason),
    };
    match xwayland_output_on(display, &conn, screen_num, deadline).map(|_| x11::missing(&conn, screen_num)) {
        Ok(Ok(None)) => AnnotationCapability::Available { backend: BACKEND.into() },
        Ok(Ok(Some(reason))) => unavailable(&reason),
        Ok(Err(_)) | Err(NoXwaylandOutput::Query(_)) => super::unknown(NO_ANSWER),
        Err(reason) => unavailable(&reason),
    }
}

/// The X11 overlay window on a compositor without wlr-layer-shell, placed on the XWayland output
/// that shows the shared Wayland output.
pub(super) struct XwaylandSurface {
    window: X11Surface,
    outputs: OutputWatch,
    bound: DisplayInfo,
    placed: OutputRect,
    follow: Follow,
}

impl XwaylandSurface {
    /// Opens the window on the XWayland output that shows `display`. Where no XWayland can stand in
    /// at all, it refuses with `no_layer_shell`, the reason a compositor without wlr-layer-shell
    /// gives. It watches for output changes before it reads the outputs, so none slips between.
    pub(super) fn open(display: &DisplayInfo, no_layer_shell: &'static str) -> Result<Self, &'static str> {
        crate::display::xwayland_session().map_err(|_| no_layer_shell)?;
        let deadline = Instant::now() + SETUP_TIMEOUT;
        let outputs = OutputWatch::open(deadline)?;
        let (conn, screen_num) = connect_xwayland(&outputs.conn, deadline).map_err(|reason| match reason {
            NoXwaylandOutput::Query(_) => x11::NO_SERVER,
            reason => reason.fixed(),
        })?;
        x11::watch_outputs(&conn, screen_num)?;
        let output = xwayland_output_on(display, &conn, screen_num, deadline).map_err(|reason| reason.fixed())?;
        let window = X11Surface::create(conn, screen_num, output.xwayland)?;
        let (bound, placed) = (display.clone(), output.xwayland);
        Ok(Self { window, outputs, bound, placed, follow: Follow::new(placed) })
    }

    /// Finds the shared output on XWayland again, and moves, hides or shows the window to match.
    /// Returns whether the window must be drawn again.
    fn check_output(&mut self, now: Instant) -> Result<bool, &'static str> {
        let (conn, screen_num) = (self.window.conn(), self.window.screen_num());
        let found =
            xwayland_output_on(&self.bound, conn, screen_num, now + SETUP_TIMEOUT).map(|output| output.xwayland);
        self.follow.checked(now, found)?;
        let moved = self.follow.area != self.placed;
        if moved {
            self.window.place(self.follow.area)?;
            self.placed = self.follow.area;
        }
        let appears = self.follow.shown && !self.window.mapped();
        self.window.set_mapped(self.follow.shown)?;
        Ok(moved || appears)
    }
}

impl Surface for XwaylandSurface {
    fn size(&self) -> (usize, usize) {
        self.window.size()
    }

    fn visible(&self) -> bool {
        self.window.mapped()
    }

    fn x11_window(&self) -> Option<u32> {
        self.window.x11_window()
    }

    fn pump(&mut self) -> Result<bool, &'static str> {
        let mut repaint = self.window.pump()?;
        let randr = self.window.take_outputs_changed();
        let wayland = self.outputs.pump()?;
        let now = Instant::now();
        if randr || wayland {
            self.follow.changed(now);
            self.window.set_mapped(self.follow.shown)?;
        }
        if self.follow.due(now) {
            repaint |= self.check_output(now)?;
        }
        Ok(repaint)
    }

    fn present(&mut self, sheet: &Sheet, dirty: &[Rect]) -> Result<bool, &'static str> {
        if !self.window.mapped() {
            return Ok(false);
        }
        self.window.present(sheet, dirty)
    }
}

/// Where the window belongs and whether it shows, from the checks of the shared output that
/// output changes call for. It follows the output while XWayland and the compositor agree on where
/// it is, hides while they do not, and gives up once they have not for `GIVE_UP`.
#[derive(Debug)]
struct Follow {
    area: OutputRect,
    shown: bool,
    recheck: Option<Instant>,
    failing: Option<Instant>,
}

impl Follow {
    fn new(area: OutputRect) -> Self {
        Self { area, shown: true, recheck: None, failing: None }
    }

    /// An output changed: hide until a check `SETTLE` after the first change, however many follow,
    /// finds where the shared output is now.
    fn changed(&mut self, now: Instant) {
        self.shown = false;
        self.recheck.get_or_insert(now + SETTLE);
    }

    fn due(&mut self, now: Instant) -> bool {
        let due = self.recheck.is_some_and(|at| now >= at);
        if due {
            self.recheck = None;
        }
        due
    }

    fn checked(&mut self, now: Instant, found: Result<OutputRect, NoXwaylandOutput>) -> Result<(), &'static str> {
        match found {
            Ok(area) => {
                (self.area, self.shown, self.failing) = (area, true, None);
                Ok(())
            }
            Err(_) => {
                self.shown = false;
                let since = *self.failing.get_or_insert(now);
                if now.duration_since(since) >= GIVE_UP {
                    return Err(LOST_OUTPUT);
                }
                self.recheck = Some(now + SETTLE);
                Ok(())
            }
        }
    }
}

/// A Wayland connection that only listens for outputs coming, going or changing.
struct OutputWatch {
    queue: EventQueue<Outputs>,
    state: Outputs,
    conn: Connection,
}

#[derive(Default)]
struct Outputs {
    globals: BTreeMap<u32, WlOutput>,
    changed: bool,
    synced: bool,
}

impl OutputWatch {
    fn open(deadline: Instant) -> Result<Self, &'static str> {
        let conn = crate::display::connect_wayland_display(deadline).map_err(|_| NO_WATCH)?;
        let mut queue = conn.new_event_queue();
        conn.display().get_registry(&queue.handle(), ());
        let mut state = Outputs::default();
        for _ in 0..2 {
            state.synced = false;
            conn.display().sync(&queue.handle(), ());
            while !state.synced {
                dispatch(&conn, &mut queue, &mut state, deadline)?;
            }
        }
        state.changed = false;
        Ok(Self { queue, state, conn })
    }

    /// Whether an output came, went or changed since the last call. Sends the binds and releases
    /// that the events it read call for.
    fn pump(&mut self) -> Result<bool, &'static str> {
        dispatch_ready(&mut self.queue, &mut self.state)?;
        match self.conn.flush() {
            Ok(()) => {}
            Err(WaylandError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => return Err(NO_WATCH),
        }
        Ok(std::mem::take(&mut self.state.changed))
    }
}

impl Dispatch<WlRegistry, ()> for Outputs {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global { name, interface, version } if interface == WlOutput::interface().name => {
                state.globals.insert(name, registry.bind(name, version.min(4), qh, ()));
                state.changed = true;
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(output) = state.globals.remove(&name) {
                    if output.version() >= 3 {
                        output.release();
                    }
                    state.changed = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, ()> for Outputs {
    fn event(state: &mut Self, _: &WlOutput, event: wl_output::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        state.changed |= matches!(event, wl_output::Event::Done);
    }
}

impl Dispatch<WlCallback, ()> for Outputs {
    fn event(state: &mut Self, _: &WlCallback, _: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        state.synced = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCALED: OutputRect = OutputRect { x: 0, y: 0, width: 6144, height: 3456 };
    const MOVED: OutputRect = OutputRect { x: 6144, y: 0, width: 6144, height: 3456 };

    #[test]
    fn output_changes_are_checked_once_settled() {
        let start = Instant::now();
        let mut follow = Follow::new(SCALED);
        assert!(!follow.due(start + GIVE_UP), "checked with no change");
        follow.changed(start);
        assert!(!follow.shown, "showed drawings where an output change may have moved the shared output");
        follow.changed(start + SETTLE / 2);
        assert!(!follow.due(start + SETTLE / 2), "checked before XWayland could catch up");
        assert!(follow.due(start + SETTLE), "a later change put the check off");
        assert!(!follow.due(start + SETTLE * 2), "checked twice for one change");
        follow.checked(start + SETTLE, Ok(SCALED)).unwrap();
        assert_eq!((follow.area, follow.shown), (SCALED, true));
    }

    #[test]
    fn windows_follow_the_output_and_hide_while_it_is_lost() {
        let start = Instant::now();
        let mut follow = Follow::new(SCALED);
        follow.checked(start, Ok(MOVED)).unwrap();
        assert_eq!((follow.area, follow.shown), (MOVED, true));

        follow.checked(start, Err(NoXwaylandOutput::Mismatch)).unwrap();
        assert!(!follow.shown, "showed drawings where XWayland and the compositor disagree");
        assert!(follow.due(start + SETTLE), "waited for another change to look again");
        follow.checked(start + SETTLE, Ok(SCALED)).unwrap();
        assert_eq!((follow.area, follow.shown), (SCALED, true));

        follow.checked(start + GIVE_UP, Err(NoXwaylandOutput::Changed)).unwrap();
        assert!(!follow.shown);
        assert!(follow.checked(start + GIVE_UP * 2 - SETTLE, Err(NoXwaylandOutput::Missing)).is_ok());
        assert_eq!(follow.checked(start + GIVE_UP * 2, Err(NoXwaylandOutput::Missing)), Err(LOST_OUTPUT));
    }
}
