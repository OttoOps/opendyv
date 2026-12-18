use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use opendyv_platform::{
    AppMatch, AppRule, KnownWindows, PrivacyPolicy, ProtectedSet, ResolveContext, RuleMode, RuleScope,
    SwayWindowTracker, WindowQuery, WindowSnapshot, WindowTracker, X11WindowTracker, primary_display,
};
use serde::{Deserialize, Serialize};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, Window, WindowClass,
};
use x11rb::wrapper::ConnectionExt as _;

use crate::supervisor::{Supervisor, deadline};
use crate::{Context, HEIGHT, WIDTH, probe_displays};

const DENIED_CLASS: &str = "tracker-front";
pub const DENIED_APP_ID: &str = "opendyv-tracker-front";
const MENU: (i16, i16, u16, u16) = (450, 300, 120, 90);
const BACK: (i16, i16, u16, u16) = (200, 150, 400, 300);
const FRONT: (i16, i16, u16, u16) = (400, 250, 400, 300);
const TOOLTIP: (i16, i16, u16, u16) = (700, 500, 100, 40);
const MANAGE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Fixture {
    pub pid: u32,
    pub back: u32,
    pub front: u32,
    pub menu: u32,
    pub tooltip: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowsProbe {
    pub capability: String,
    pub focus_known: bool,
    pub popups_known: bool,
    pub shown_workspaces: Vec<(String, Rect)>,
    pub windows: Vec<ProbedWindow>,
    pub protected: Vec<(u64, String)>,
    pub output_masks: Vec<(Rect, String)>,
}

pub type Rect = (i32, i32, u32, u32);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbedWindow {
    pub id: u64,
    pub app_id: Option<String>,
    pub wm_class: Option<String>,
    pub wm_instance: Option<String>,
    pub title: Option<String>,
    pub executable: Option<String>,
    pub pid: Option<u32>,
    pub bounds: Rect,
    pub display: Option<u32>,
    pub z_index: u32,
    pub workspace: Option<String>,
    pub window_type: String,
    pub transient_for: Option<u64>,
    pub is_focused: bool,
    pub is_visible: bool,
    pub is_minimized: bool,
    pub is_override_redirect: bool,
    pub is_self: bool,
}

impl WindowsProbe {
    pub fn app(&self, app_id: &str) -> Result<&ProbedWindow> {
        self.windows
            .iter()
            .find(|window| window.app_id.as_deref() == Some(app_id))
            .with_context(|| format!("no window has app_id {app_id:?} in the tracker's reading: {self:#?}"))
    }

    pub fn protection_of(&self, id: u64) -> Option<&str> {
        self.protected.iter().find(|(window, _)| *window == id).map(|(_, reason)| reason.as_str())
    }

    fn window(&self, id: u32) -> Result<&ProbedWindow> {
        self.windows
            .iter()
            .find(|window| window.id == u64::from(id))
            .with_context(|| format!("window {id:#x} is missing from the tracker's reading: {self:#?}"))
    }

    fn protection(&self, id: u32) -> Option<&str> {
        self.protection_of(u64::from(id))
    }

    pub fn focused(&self) -> Vec<u64> {
        self.windows.iter().filter(|window| window.is_focused).map(|window| window.id).collect()
    }
}

pub fn run_probe_windows() -> ExitCode {
    match probe() {
        Ok(probe) => match serde_json::to_writer(io::stdout(), &probe) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("cannot serialize the window probe: {error}");
                ExitCode::FAILURE
            }
        },
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
    }
}

fn probe() -> Result<WindowsProbe> {
    let query = match std::env::var_os("SWAYSOCK") {
        Some(_) => SwayWindowTracker::from_env().map_err(anyhow::Error::msg)?.query(),
        None => X11WindowTracker::new(None).query(),
    }
    .map_err(anyhow::Error::msg)?;
    let probe_query = query.clone();
    let snapshot = WindowSnapshot::new(1, query).context("the tracker's reading is not a valid snapshot")?;
    let deny = |id: &str, matcher: AppMatch| AppRule {
        enabled: true,
        id: id.into(),
        label: "Tracker front".into(),
        mode: RuleMode::Deny,
        matcher,
        scope: RuleScope::Session,
    };
    let rules = vec![
        deny("deny-tracker-front-class", AppMatch { wm_class: Some(DENIED_CLASS.into()), ..AppMatch::default() }),
        deny("deny-tracker-front-app", AppMatch { app_id: Some(DENIED_APP_ID.into()), ..AppMatch::default() }),
    ];
    let policy = PrivacyPolicy { app_rules: rules, ..PrivacyPolicy::default() };
    let known = KnownWindows::seeded_from(&snapshot);
    let excluded = BTreeSet::new();
    let display = primary_display().context("cannot read the primary display")?;
    let now = Instant::now();
    let context = ResolveContext {
        now,
        pixels_at: now,
        display: &display,
        max_snapshot_age: Duration::from_secs(60),
        known_windows: &known,
        excluded_workspaces: &excluded,
        excluded_displays: &[],
        overlay_window: None,
    };
    let set = ProtectedSet::resolve(&policy, Some(&snapshot), &context)
        .map_err(|error| anyhow::anyhow!("cannot resolve the protected set: {error}"))?;
    let protected = probe_query
        .windows
        .iter()
        .filter_map(|window| set.window(window.id).map(|protection| (window.id.0, protection.reason)))
        .map(|(id, reason)| Ok((id, serde_json::to_value(reason)?.as_str().unwrap_or_default().to_owned())))
        .collect::<Result<_>>()?;
    let output_masks = set
        .rects()
        .iter()
        .filter(|protected| protected.window.is_none())
        .map(|protected| {
            let reason = serde_json::to_value(protected.protection.reason)?;
            Ok((bounds(protected.rect), reason.as_str().unwrap_or_default().to_owned()))
        })
        .collect::<Result<_>>()?;
    describe(probe_query, protected, output_masks)
}

fn bounds(r: opendyv_platform::WindowRect) -> Rect {
    (r.x, r.y, r.width, r.height)
}

fn describe(
    query: WindowQuery,
    protected: Vec<(u64, String)>,
    output_masks: Vec<(Rect, String)>,
) -> Result<WindowsProbe> {
    let rect = bounds;
    let capability = serde_json::to_value(&query.capability)?["capability"].as_str().unwrap_or_default().to_owned();
    let windows = query
        .windows
        .into_iter()
        .map(|window| {
            Ok(ProbedWindow {
                id: window.id.0,
                window_type: serde_json::to_value(window.window_type)?.as_str().unwrap_or_default().to_owned(),
                app_id: window.app_id,
                wm_class: window.wm_class,
                wm_instance: window.wm_instance,
                title: window.title,
                executable: window.executable,
                pid: window.pid,
                bounds: rect(window.bounds),
                display: window.display,
                z_index: window.z_index,
                workspace: window.workspace,
                transient_for: window.transient_for.map(|id| id.0),
                is_focused: window.is_focused,
                is_visible: window.is_visible,
                is_minimized: window.is_minimized,
                is_override_redirect: window.is_override_redirect,
                is_self: window.is_self,
            })
        })
        .collect::<Result<_>>()?;
    Ok(WindowsProbe {
        capability,
        focus_known: query.focus_known,
        popups_known: query.popups_known,
        shown_workspaces: query
            .shown_workspaces
            .into_iter()
            .map(|workspace| (workspace.name, rect(workspace.bounds)))
            .collect(),
        windows,
        protected,
        output_masks,
    })
}

pub fn probe_windows(supervisor: &mut Supervisor, until: Instant) -> Result<WindowsProbe> {
    let exe = std::env::current_exe().context("cannot locate opendyv-lab-smoke for the window probe")?;
    let output = supervisor.run_named("probe-windows", exe, ["probe-windows"], until)?;
    serde_json::from_slice(&output.stdout).context("cannot parse the window probe JSON")
}

pub fn run_fixture(out: Option<&Path>, managed: bool) -> ExitCode {
    let Some(out) = out else {
        eprintln!("window-fixture requires --fixture-out");
        return ExitCode::FAILURE;
    };
    match fixture(out, managed) {
        Ok(never) => match never {},
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
    }
}

enum Never {}

fn fixture(out: &Path, managed: bool) -> Result<Never> {
    let (conn, screen_num) = x11rb::connect(None).context("cannot connect to the lab X server")?;
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let intern = |name: &str| -> Result<Atom> { Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom) };
    let utf8 = intern("UTF8_STRING")?;
    let net_name = intern("_NET_WM_NAME")?;
    let net_pid = intern("_NET_WM_PID")?;
    let net_type = intern("_NET_WM_WINDOW_TYPE")?;
    let active = intern("_NET_ACTIVE_WINDOW")?;
    let extents = intern("_NET_FRAME_EXTENTS")?;
    let pid = std::process::id();

    let create = |(x, y, width, height): (i16, i16, u16, u16), popup: bool| -> Result<Window> {
        let window = conn.generate_id()?;
        let aux = CreateWindowAux::new().background_pixel(screen.white_pixel).override_redirect(u32::from(popup));
        conn.create_window(0, window, root, x, y, width, height, 0, WindowClass::INPUT_OUTPUT, 0, &aux)?;
        Ok(window)
    };
    let name = |window: Window, instance: &str, title: &str| -> Result<()> {
        conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            format!("{instance}\0OpendyvTracker\0").as_bytes(),
        )?;
        conn.change_property8(PropMode::REPLACE, window, net_name, utf8, title.as_bytes())?;
        conn.change_property8(PropMode::REPLACE, window, AtomEnum::WM_NAME, AtomEnum::STRING, title.as_bytes())?;
        conn.change_property32(PropMode::REPLACE, window, net_pid, AtomEnum::CARDINAL, &[pid])?;
        Ok(())
    };
    let place = |window: Window, (x, y, width, height): (i16, i16, u16, u16)| -> Result<()> {
        let hints =
            [3u32, x as u32, y as u32, u32::from(width), u32::from(height), 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        conn.change_property32(PropMode::REPLACE, window, AtomEnum::WM_NORMAL_HINTS, AtomEnum::WM_SIZE_HINTS, &hints)?;
        Ok(())
    };

    let back = create(BACK, false)?;
    name(back, "tracker-back", "Tracker back")?;
    place(back, BACK)?;
    conn.map_window(back)?;
    let front = create(FRONT, false)?;
    name(front, DENIED_CLASS, "Tracker front")?;
    place(front, FRONT)?;
    conn.map_window(front)?;
    conn.flush()?;

    if managed {
        let started = Instant::now();
        let mut asked = false;
        loop {
            let focused = conn.get_property(false, root, active, AtomEnum::WINDOW, 0, 1)?.reply()?;
            let framed = [back, front].into_iter().map(|window| {
                Ok::<_, anyhow::Error>(
                    conn.get_property(false, window, extents, AtomEnum::CARDINAL, 0, 4)?.reply()?.value_len == 4,
                )
            });
            let framed = framed.collect::<Result<Vec<_>>>()?.into_iter().all(|framed| framed);
            if framed && focused.value32().and_then(|mut value| value.next()) == Some(front) {
                break;
            }
            ensure!(started.elapsed() < MANAGE_TIMEOUT, "openbox did not frame and focus the fixture windows");
            if !asked && started.elapsed() > Duration::from_secs(2) {
                let event = ClientMessageEvent::new(32, front, active, [2, x11rb::CURRENT_TIME, 0, 0, 0]);
                let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
                conn.send_event(false, root, mask, event)?;
                conn.flush()?;
                asked = true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    let menu = create(MENU, true)?;
    conn.change_property32(PropMode::REPLACE, menu, net_pid, AtomEnum::CARDINAL, &[pid])?;
    let popup_menu = intern("_NET_WM_WINDOW_TYPE_POPUP_MENU")?;
    conn.change_property32(PropMode::REPLACE, menu, net_type, AtomEnum::ATOM, &[popup_menu])?;
    conn.map_window(menu)?;
    let tooltip = create(TOOLTIP, true)?;
    let tooltip_type = intern("_NET_WM_WINDOW_TYPE_TOOLTIP")?;
    conn.change_property32(PropMode::REPLACE, tooltip, net_type, AtomEnum::ATOM, &[tooltip_type])?;
    conn.change_property32(PropMode::REPLACE, tooltip, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, &[front])?;
    conn.map_window(tooltip)?;
    conn.get_input_focus()?.reply()?;

    let fixture = Fixture { pid, back, front, menu, tooltip };
    let partial = out.with_extension("partial");
    std::fs::write(&partial, serde_json::to_vec(&fixture)?)?;
    std::fs::rename(&partial, out)?;
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

pub fn verify(supervisor: &mut Supervisor, context: &Context, managed: bool) -> Result<()> {
    let out = supervisor.dir().join(if managed { "windows-openbox.json" } else { "windows-bare.json" });
    let exe = std::env::current_exe().context("cannot locate opendyv-lab-smoke for the window fixture")?;
    let mut args = vec![OsStr::new("window-fixture"), OsStr::new("--fixture-out"), out.as_os_str()];
    if managed {
        args.push(OsStr::new("--fixture-wm"));
    }
    let daemon = supervisor.start("window-fixture", &exe, args)?;
    let fixture: Fixture = supervisor.wait_for(context.timeout, "the window fixture to map its windows", |_, _| {
        match std::fs::read(&out) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    })?;
    let displays = probe_displays(supervisor, deadline(context.timeout)?)?;
    let probe = probe_windows(supervisor, deadline(context.timeout)?)?;
    if managed {
        check_managed(supervisor, context, &fixture, &probe, displays.primary.id)?;
    } else {
        check_bare(&fixture, &probe, displays.primary.id)?;
    }
    supervisor.kill_daemon(daemon, deadline(context.timeout)?)
}

fn check_common(fixture: &Fixture, probe: &WindowsProbe, display: u32) -> Result<()> {
    ensure!(probe.capability == "full", "expected a full X11 reading, got {:?}", probe.capability);
    ensure!(
        probe.popups_known && probe.output_masks.is_empty(),
        "X11 lists its popups, so no protected window covers an output: {probe:?}"
    );
    for (id, instance, title) in
        [(fixture.back, "tracker-back", "Tracker back"), (fixture.front, DENIED_CLASS, "Tracker front")]
    {
        let window = probe.window(id)?;
        ensure!(
            window.wm_instance.as_deref() == Some(instance)
                && window.wm_class.as_deref() == Some("OpendyvTracker")
                && window.title.as_deref() == Some(title),
            "unexpected identity for {id:#x}: {window:?}"
        );
        ensure!(
            window.pid == Some(fixture.pid)
                && window.executable.as_deref() == Some("opendyv-lab-smoke")
                && !window.is_self
                && window.display == Some(display)
                && window.window_type == "normal"
                && !window.is_override_redirect,
            "unexpected process, display or type for {id:#x}: {window:?}"
        );
    }
    let menu = probe.window(fixture.menu)?;
    ensure!(
        menu.is_override_redirect
            && menu.is_visible
            && menu.window_type == "popup_menu"
            && menu.pid == Some(fixture.pid)
            && menu.bounds == rect(MENU)
            && menu.workspace.is_none(),
        "unexpected override-redirect menu: {menu:?}"
    );
    let tooltip = probe.window(fixture.tooltip)?;
    ensure!(
        tooltip.is_override_redirect
            && tooltip.is_visible
            && tooltip.window_type == "tooltip"
            && tooltip.transient_for == Some(u64::from(fixture.front))
            && tooltip.pid.is_none()
            && tooltip.bounds == rect(TOOLTIP),
        "unexpected override-redirect tooltip: {tooltip:?}"
    );
    let z = |id| probe.window(id).map(|window| window.z_index);
    ensure!(
        z(fixture.menu)? < z(fixture.front)?
            && z(fixture.tooltip)? < z(fixture.front)?
            && z(fixture.front)? < z(fixture.back)?,
        "unexpected stacking order: {:?}",
        probe.windows.iter().map(|window| (window.id, window.z_index)).collect::<Vec<_>>()
    );
    let protections = [
        (fixture.front, Some("denied_app")),
        (fixture.menu, Some("protected_owner")),
        (fixture.tooltip, Some("protected_owner")),
        (fixture.back, None),
    ];
    for (id, expected) in protections {
        ensure!(
            probe.protection(id) == expected,
            "expected {expected:?} for {id:#x}, got {:?} in {:?}",
            probe.protection(id),
            probe.protected
        );
    }
    Ok(())
}

fn check_bare(fixture: &Fixture, probe: &WindowsProbe, display: u32) -> Result<()> {
    check_common(fixture, probe, display)?;
    ensure!(
        !probe.focus_known && probe.focused().is_empty(),
        "focus must be unknown without a window manager: {probe:?}"
    );
    ensure!(probe.shown_workspaces.is_empty(), "no workspace is shown without a window manager: {probe:?}");
    for (id, expected) in [(fixture.back, BACK), (fixture.front, FRONT)] {
        let window = probe.window(id)?;
        ensure!(window.bounds == rect(expected) && window.workspace.is_none(), "unexpected bare window: {window:?}");
    }
    ensure!(
        probe.window(fixture.tooltip)?.z_index < probe.window(fixture.menu)?.z_index,
        "the tooltip mapped last must be on top"
    );
    Ok(())
}

fn check_managed(
    supervisor: &mut Supervisor,
    context: &Context,
    fixture: &Fixture,
    probe: &WindowsProbe,
    display: u32,
) -> Result<()> {
    check_common(fixture, probe, display)?;
    ensure!(probe.focus_known, "openbox reports focus through _NET_ACTIVE_WINDOW: {probe:?}");
    ensure!(probe.focused() == [u64::from(fixture.front)], "expected the front window focused: {:?}", probe.focused());
    let [(workspace, area)] = probe.shown_workspaces.as_slice() else {
        bail!("expected one shown workspace, got {:?}", probe.shown_workspaces);
    };
    ensure!(*area == (0, 0, WIDTH, HEIGHT), "the shown workspace must cover the screen: {area:?}");
    for id in [fixture.back, fixture.front] {
        let window = probe.window(id)?;
        let expected = framed_bounds(supervisor, context, id)?;
        ensure!(window.bounds == expected, "bounds of {id:#x} are {:?}, the frame is {expected:?}", window.bounds);
        ensure!(window.workspace.as_ref() == Some(workspace), "unexpected workspace for {id:#x}: {window:?}");
        ensure!(window.is_visible && !window.is_minimized, "window {id:#x} must be shown: {window:?}");
    }
    (context.say)(&format!(
        "window tracking (x11 openbox): {} windows, front {:?} and back {:?} framed, focus on front, menu and tooltip override-redirect above",
        probe.windows.len(),
        probe.window(fixture.front)?.bounds,
        probe.window(fixture.back)?.bounds,
    ));

    supervisor.run("wmctrl", ["-i", "-a", &format!("{:#x}", fixture.back)], deadline(context.timeout)?)?;
    let raised = supervisor.wait_for(context.timeout, "the back window to take focus", |supervisor, until| {
        let probe = probe_windows(supervisor, until)?;
        Ok((probe.focused() == [u64::from(fixture.back)]).then_some(probe))
    })?;
    ensure!(
        raised.window(fixture.back)?.z_index < raised.window(fixture.front)?.z_index,
        "activating the back window must raise it above the front window: {raised:?}"
    );

    supervisor.run("xdotool", ["windowminimize", "--sync", &fixture.back.to_string()], deadline(context.timeout)?)?;
    let minimized = supervisor.wait_for(context.timeout, "the back window to minimize", |supervisor, until| {
        let probe = probe_windows(supervisor, until)?;
        Ok(probe.window(fixture.back)?.is_minimized.then_some(probe))
    })?;
    let back = minimized.window(fixture.back)?;
    ensure!(!back.is_visible, "a minimized window is not visible: {back:?}");
    (context.say)("window tracking (x11 openbox): activation raises and focuses the back window, minimizing hides it");
    Ok(())
}

fn framed_bounds(supervisor: &mut Supervisor, context: &Context, id: u32) -> Result<Rect> {
    let hex = format!("{id:#x}");
    let info = supervisor.run("xwininfo", ["-id", &hex], deadline(context.timeout)?)?.stdout_text();
    let field = |name: &str| -> Result<i64> {
        info.lines()
            .find_map(|line| line.trim().strip_prefix(name))
            .and_then(|value| value.trim().parse().ok())
            .with_context(|| format!("xwininfo has no {name:?} for {hex}: {info}"))
    };
    let (x, y, width, height) =
        (field("Absolute upper-left X:")?, field("Absolute upper-left Y:")?, field("Width:")?, field("Height:")?);
    let extents = supervisor
        .run("xprop", ["-id", &hex, "-notype", "_NET_FRAME_EXTENTS"], deadline(context.timeout)?)?
        .stdout_text();
    let values: Vec<i64> = extents
        .split_once('=')
        .map(|(_, list)| list.split(',').filter_map(|value| value.trim().parse().ok()).collect())
        .unwrap_or_default();
    let [left, right, top, bottom] = values[..] else {
        bail!("openbox set no _NET_FRAME_EXTENTS on {hex}: {extents}");
    };
    ensure!(top > 0, "openbox draws a title bar, so the top extent of {hex} must be positive: {extents}");
    Ok((
        i32::try_from(x - left)?,
        i32::try_from(y - top)?,
        u32::try_from(width + left + right)?,
        u32::try_from(height + top + bottom)?,
    ))
}

fn rect((x, y, width, height): (i16, i16, u16, u16)) -> Rect {
    (i32::from(x), i32::from(y), u32::from(width), u32::from(height))
}
