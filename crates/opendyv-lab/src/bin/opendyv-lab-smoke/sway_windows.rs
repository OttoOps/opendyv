use std::ffi::OsStr;
use std::io;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;

use anyhow::{Context as _, Result, anyhow, ensure};
use opendyv_lab::fiducial::Rgb;
use serde::{Deserialize, Serialize};
use softbuffer::{Context as Drawing, Surface};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::window::{Window, WindowId};

use crate::capture::Frame;
use crate::supervisor::{Supervisor, deadline};
use crate::windows::{DENIED_APP_ID, ProbedWindow, WindowsProbe, probe_windows};
use crate::{Context, HEIGHT, WIDTH, probe_displays};

const BACK_APP_ID: &str = "opendyv-tracker-back";
const BACK_FILL: Rgb = Rgb::new(0, 0, 255);
const FRONT_FILL: Rgb = Rgb::new(255, 255, 0);
const FOCUSED: Rgb = Rgb::new(255, 0, 0);
const UNFOCUSED: Rgb = Rgb::new(0, 255, 0);
const BACK_AT: (i32, i32) = (100, 80);
const FRONT_AT: (i32, i32) = (700, 300);
const BACK_BORDER: u32 = 4;
const FRONT_BORDER: u32 = 3;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Fixture {
    pid: u32,
}

pub fn run_fixture(out: Option<&Path>) -> ExitCode {
    let Some(out) = out else {
        eprintln!("sway-window-fixture requires --fixture-out");
        return ExitCode::FAILURE;
    };
    let result = EventLoop::new().map_err(anyhow::Error::from).and_then(|event_loop| {
        let mut app = FixtureApp { out: out.to_owned(), windows: Vec::new(), written: false, failure: None };
        event_loop.run_app(&mut app)?;
        app.failure.map_or(Ok(()), Err)
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
    }
}

struct Painted {
    window: Rc<Window>,
    surface: Surface<Rc<Window>, Rc<Window>>,
    fill: Rgb,
    presented: bool,
}

struct FixtureApp {
    out: PathBuf,
    windows: Vec<Painted>,
    written: bool,
    failure: Option<anyhow::Error>,
}

impl FixtureApp {
    fn open(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        for (app_id, title, fill) in
            [(BACK_APP_ID, "Tracker back", BACK_FILL), (DENIED_APP_ID, "Tracker front", FRONT_FILL)]
        {
            let attributes = Window::default_attributes()
                .with_title(title)
                .with_name(app_id, "")
                .with_inner_size(LogicalSize::new(320.0, 240.0));
            let window = Rc::new(event_loop.create_window(attributes)?);
            let drawing = Drawing::new(window.clone()).map_err(|error| anyhow!("cannot draw on {app_id}: {error}"))?;
            let surface =
                Surface::new(&drawing, window.clone()).map_err(|error| anyhow!("cannot draw on {app_id}: {error}"))?;
            window.request_redraw();
            self.windows.push(Painted { window, surface, fill, presented: false });
        }
        Ok(())
    }

    fn paint(&mut self, id: WindowId) -> Result<()> {
        let Some(painted) = self.windows.iter_mut().find(|painted| painted.window.id() == id) else { return Ok(()) };
        let size = painted.window.inner_size();
        let (Some(width), Some(height)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return Ok(());
        };
        painted.surface.resize(width, height).map_err(|error| anyhow!("cannot resize: {error}"))?;
        let mut buffer = painted.surface.buffer_mut().map_err(|error| anyhow!("cannot map: {error}"))?;
        let Rgb { r, g, b } = painted.fill;
        buffer.fill(u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b));
        buffer.present().map_err(|error| anyhow!("cannot present: {error}"))?;
        painted.presented = true;
        if !self.written && self.windows.iter().all(|painted| painted.presented) {
            let partial = self.out.with_extension("partial");
            std::fs::write(&partial, serde_json::to_vec(&Fixture { pid: std::process::id() })?)?;
            std::fs::rename(&partial, &self.out)?;
            self.written = true;
        }
        Ok(())
    }

    fn fail(&mut self, event_loop: &ActiveEventLoop, error: anyhow::Error) {
        self.failure = Some(error);
        event_loop.exit();
    }
}

impl ApplicationHandler for FixtureApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.windows.is_empty()
            && let Err(error) = self.open(event_loop)
        {
            self.fail(event_loop, error);
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let result = match event {
            WindowEvent::RedrawRequested => self.paint(id),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.windows.iter().filter(|painted| painted.window.id() == id).for_each(|p| p.window.request_redraw());
                Ok(())
            }
            _ => Ok(()),
        };
        if let Err(error) = result {
            self.fail(event_loop, error);
        }
    }
}

pub fn verify(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
    let colors = |class: &str, color: &str| format!("client.{class} {color} {color} #ffffff {color} {color}");
    let place = |app_id: &str, border: &str, (x, y): (i32, i32)| {
        format!(r#"for_window [app_id="^{app_id}$"] "floating enable, border {border}, move position {x} {y}""#)
    };
    for command in [
        colors("focused", "#ff0000"),
        colors("focused_inactive", "#00ff00"),
        colors("unfocused", "#00ff00"),
        place(BACK_APP_ID, &format!("pixel {BACK_BORDER}"), BACK_AT),
        place(DENIED_APP_ID, &format!("normal {FRONT_BORDER}"), FRONT_AT),
        format!("seat seat0 cursor set {} 0", WIDTH - 1),
    ] {
        swaymsg(supervisor, context, &command)?;
    }

    let out = supervisor.dir().join("windows-sway.json");
    let exe = std::env::current_exe().context("cannot locate opendyv-lab-smoke for the window fixture")?;
    let args = [OsStr::new("sway-window-fixture"), OsStr::new("--fixture-out"), out.as_os_str()];
    let daemon = supervisor.start("sway-window-fixture", &exe, args)?;
    let fixture: Fixture =
        supervisor.wait_for(context.timeout, "the fixture to paint its windows", |_, _| match std::fs::read(&out) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        })?;
    swaymsg(supervisor, context, &format!(r#"[app_id="^{DENIED_APP_ID}$"] focus"#))?;
    let screen = supervisor.dir().join("windows-sway.ppm");
    let mut last = None;
    let placed = supervisor.wait_for(
        context.timeout,
        "sway to place, focus and draw the fixture windows",
        |supervisor, until| {
            let probe = probe_windows(supervisor, until)?;
            let frame = crate::wayland::capture_screen(supervisor, until, &screen)?;
            match check_placed(&probe, &frame) {
                Ok(edges) => Ok(Some((probe, edges))),
                Err(error) => {
                    last = Some(error);
                    Ok(None)
                }
            }
        },
    );
    let (probe, (back_edges, front_edges)) = placed.map_err(|error| match last.take() {
        Some(last) => error.context(format!("last check: {last:#}")),
        None => error,
    })?;
    let display = probe_displays(supervisor, deadline(context.timeout)?)?.primary.id;
    check_reading(&probe, &fixture, display)?;
    let back = probe.app(BACK_APP_ID)?;
    let front = probe.app(DENIED_APP_ID)?;
    ensure!(
        back_edges == (BACK_BORDER, BACK_BORDER),
        "the back window has a {BACK_BORDER} px border, but its bounds hold {back_edges:?} px of decoration at the left and top"
    );
    ensure!(
        front_edges.0 == FRONT_BORDER && front_edges.1 > FRONT_BORDER + 8,
        "the front window has a {FRONT_BORDER} px border under a title bar, but its bounds hold {front_edges:?} px of decoration at the left and top"
    );
    ensure!(
        probe.protection_of(front.id) == Some("denied_app") && probe.protection_of(back.id).is_none(),
        "only the front window is denied: {:?}",
        probe.protected
    );
    let output = (0, 0, WIDTH, HEIGHT);
    ensure!(
        probe.output_masks == [(output, "unowned_popup".to_owned())],
        "sway lists no popups, so the shown denied window must protect its whole output: {:?}",
        probe.output_masks
    );
    (context.say)(&format!(
        "window tracking (sway): back {:?} with a {BACK_BORDER} px border, front {:?} with {} px of border and title bar on top, both matched to the decorations grim captured; focus on front, the denied front window protects the whole output",
        back.bounds, front.bounds, front_edges.1
    ));

    swaymsg(supervisor, context, &format!(r#"[app_id="^{BACK_APP_ID}$"] focus"#))?;
    let raised = wait_for_probe(supervisor, context, "the back window to take focus", |probe| {
        probe.app(BACK_APP_ID).is_ok_and(|back| probe.focused() == [back.id])
    })?;
    let (back, front) = (raised.app(BACK_APP_ID)?, raised.app(DENIED_APP_ID)?);
    ensure!(back.z_index < front.z_index, "a focused floating window is raised above the others: {raised:?}");

    swaymsg(supervisor, context, &format!(r#"[app_id="^{DENIED_APP_ID}$"] move container to workspace 2"#))?;
    let moved = wait_for_probe(supervisor, context, "the front window to move to workspace 2", |probe| {
        probe.app(DENIED_APP_ID).is_ok_and(|front| front.workspace.as_deref() == Some("2"))
    })?;
    let front = moved.app(DENIED_APP_ID)?;
    ensure!(!front.is_visible && !front.is_minimized, "a window on a hidden workspace is not shown: {front:?}");
    ensure!(
        moved.output_masks.is_empty() && moved.protection_of(front.id) == Some("denied_app"),
        "a hidden denied window stays protected but no longer covers the output: {moved:?}"
    );
    ensure!(
        moved.shown_workspaces == [("1".to_owned(), output)],
        "only workspace 1 is shown: {:?}",
        moved.shown_workspaces
    );
    (context.say)(
        "window tracking (sway): focusing the back window raises it; on workspace 2 the denied window is hidden and the output is no longer covered",
    );
    supervisor.kill_daemon(daemon, deadline(context.timeout)?)
}

fn swaymsg(supervisor: &mut Supervisor, context: &Context, command: &str) -> Result<()> {
    supervisor.run("swaymsg", ["--raw", command], deadline(context.timeout)?)?;
    Ok(())
}

fn wait_for_probe(
    supervisor: &mut Supervisor,
    context: &Context,
    what: &str,
    ready: impl Fn(&WindowsProbe) -> bool,
) -> Result<WindowsProbe> {
    supervisor.wait_for(context.timeout, what, |supervisor, until| {
        let probe = probe_windows(supervisor, until)?;
        Ok(ready(&probe).then_some(probe))
    })
}

/// The windows sit where sway was told to move them, the front one has focus, and the screen shows
/// each one's decorations exactly at its bounds.
fn check_placed(probe: &WindowsProbe, frame: &Frame) -> Result<((u32, u32), (u32, u32))> {
    let (back, front) = (probe.app(BACK_APP_ID)?, probe.app(DENIED_APP_ID)?);
    for (window, (x, y)) in [(back, BACK_AT), (front, FRONT_AT)] {
        ensure!((window.bounds.0, window.bounds.1) == (x, y), "{:?} does not start at ({x}, {y})", window.bounds);
    }
    ensure!(probe.focused() == [front.id], "the front window does not have focus yet: {:?}", probe.focused());
    Ok((check_pixels(frame, back, BACK_FILL, UNFOCUSED)?, check_pixels(frame, front, FRONT_FILL, FOCUSED)?))
}

fn check_reading(probe: &WindowsProbe, fixture: &Fixture, display: u32) -> Result<()> {
    ensure!(probe.capability == "full", "expected a full sway reading, got {:?}", probe.capability);
    ensure!(probe.focus_known && !probe.popups_known, "sway knows focus but lists no popups: {probe:?}");
    ensure!(
        probe.shown_workspaces == [("1".to_owned(), (0, 0, WIDTH, HEIGHT))],
        "workspace 1 must fill the output: {:?}",
        probe.shown_workspaces
    );
    for (app_id, title) in [(BACK_APP_ID, "Tracker back"), (DENIED_APP_ID, "Tracker front")] {
        let window = probe.app(app_id)?;
        ensure!(
            window.title.as_deref() == Some(title)
                && window.pid == Some(fixture.pid)
                && window.executable.as_deref() == Some("opendyv-lab-smoke")
                && window.wm_class.is_none()
                && window.window_type == "normal"
                && window.workspace.as_deref() == Some("1")
                && window.display == Some(display)
                && window.is_visible
                && !window.is_minimized
                && !window.is_self,
            "unexpected identity or placement for {app_id}: {window:?}"
        );
    }
    let (back, front) = (probe.app(BACK_APP_ID)?, probe.app(DENIED_APP_ID)?);
    ensure!(front.is_focused && !back.is_focused, "the front window has focus: {probe:?}");
    ensure!(front.z_index < back.z_index, "the focused floating window is on top: {probe:?}");
    Ok(())
}

/// Checks the bounds against the captured screen: the outermost rows and columns inside them are
/// decoration, the pixels just outside are not, and the middle is the window's own fill. Returns
/// how many decoration pixels sit at the left edge and at the top edge.
fn check_pixels(frame: &Frame, window: &ProbedWindow, fill: Rgb, decoration: Rgb) -> Result<(u32, u32)> {
    let (x, y, width, height) = window.bounds;
    let (left, top) = (u32::try_from(x)?, u32::try_from(y)?);
    let (right, bottom) = (left + width - 1, top + height - 1);
    ensure!(
        right + 1 < frame.width && bottom + 1 < frame.height && left > 0 && top > 0,
        "{:?} touches the screen edge",
        window.bounds
    );
    let (middle_x, middle_y) = (left + width / 2, top + height / 2);
    let at = |x: u32, y: u32| frame.pixel(x, y);
    let inside = [
        (left, top),
        (right, top),
        (left, bottom),
        (right, bottom),
        (left, middle_y),
        (right, middle_y),
        (middle_x, bottom),
    ];
    for (x, y) in inside {
        ensure!(at(x, y) == decoration, "{:?} at ({x}, {y}) inside {:?} is not decoration", at(x, y), window.bounds);
    }
    let outside = [
        (left - 1, middle_y),
        (right + 1, middle_y),
        (middle_x, top - 1),
        (middle_x, bottom + 1),
        (left - 1, top - 1),
        (right + 1, bottom + 1),
    ];
    for (x, y) in outside {
        let pixel = at(x, y);
        ensure!(
            pixel != decoration && pixel != fill,
            "{pixel:?} at ({x}, {y}) outside {:?} belongs to the window",
            window.bounds
        );
    }
    ensure!(
        at(middle_x, middle_y) == fill,
        "the middle of {:?} is {:?}, not the window's fill",
        window.bounds,
        at(middle_x, middle_y)
    );
    let run = |points: &mut dyn Iterator<Item = (u32, u32)>| {
        points.take_while(|&(x, y)| at(x, y) == decoration).count() as u32
    };
    let clear_of_title = left + width * 3 / 4;
    Ok((run(&mut (left..=right).map(|x| (x, middle_y))), run(&mut (top..=bottom).map(|y| (clear_of_title, y)))))
}
