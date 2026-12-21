#[cfg(target_os = "linux")]
mod a11y_password;
#[cfg(target_os = "linux")]
mod orders;
#[cfg(target_os = "linux")]
mod terminal;

use std::fs::OpenOptions;
use std::io::{self, BufWriter, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
use clap::{Parser, ValueEnum};
use opendyv_lab::fiducial::{Channel, Pattern};
use opendyv_lab::privacy_check::MAGENTA;
use opendyv_lab::record::{self, Event, Modifiers, Record, WheelButtons};
use softbuffer::{Context, Surface};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize, PhysicalSize};
use winit::event::{DeviceEvent, DeviceId, ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, DeviceEvents, EventLoop, EventLoopProxy};
use winit::window::{Fullscreen, Window, WindowId, WindowLevel};

#[derive(Debug, Parser)]
#[command(name = "opendyv-lab", about = "Fiducial target window that logs every input event it receives as JSONL")]
struct Args {
    #[arg(
        long,
        env = "OPENDYV_LAB_LOG",
        help = "JSONL output path, created new with mode 0600; stdout when unset or \"-\""
    )]
    log: Option<PathBuf>,

    #[arg(long, help = "Invert the fiducial colors to distinguish a second desktop")]
    invert: bool,

    #[arg(long, value_enum, conflicts_with_all = ["invert", "decoy"], help = "Invert one fiducial color channel")]
    #[cfg_attr(target_os = "linux", arg(conflicts_with_all = ["notes", "orders", "terminal", "a11y_password_rect"]))]
    flip_channel: Option<Channel>,

    #[arg(long, help = "Open a 1280x720 window instead of going fullscreen")]
    windowed: bool,

    #[arg(
        long,
        conflicts_with = "invert",
        help = "Open a solid bright magenta (#FF00FF) decoy window for privacy-firewall testing"
    )]
    #[cfg_attr(target_os = "linux", arg(conflicts_with_all = ["notes", "terminal", "orders"]))]
    decoy: bool,

    #[arg(long, value_name = "TITLE", default_value = "opendyv-lab", help = "Window title")]
    title: String,

    #[cfg(target_os = "linux")]
    #[arg(
        long,
        value_name = "ID",
        help = "Wayland app_id and X11 WM_CLASS (general and instance) for window identity rules"
    )]
    app_id: Option<String>,

    #[arg(
        long,
        value_name = "WxH",
        value_parser = parse_size,
        help = "Initial logical window size when windowed or --decoy (default 1280x720, or 320x220 for --decoy)"
    )]
    size: Option<(u32, u32)>,

    #[arg(
        long,
        value_name = "X,Y",
        value_parser = parse_position,
        help = "Optional initial logical window position when windowed or --decoy"
    )]
    position: Option<(i32, i32)>,

    #[arg(long, help = "Request a borderless, undecorated window")]
    undecorated: bool,

    #[arg(long, help = "Request always-on-top stacking level")]
    always_on_top: bool,

    #[arg(long, value_enum, default_value_t = Backend::Auto, help = "Display server to connect to")]
    backend: Backend,

    #[arg(long, default_value_t = 0, help = "Optional periodic redraw interval in milliseconds (0 disables)")]
    redraw_ms: u64,

    #[arg(long, help = "Optional Unix socket path for ordered Event::Marker acknowledgments")]
    barrier_sock: Option<PathBuf>,

    #[cfg(target_os = "linux")]
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with_all = ["windowed", "invert", "redraw_ms", "orders"],
        help = "Edit FILE as plain text at 1280x720: type to edit, Ctrl+S saves. Logs to $XDG_STATE_HOME/opendyv-lab-notes.jsonl unless --log is set"
    )]
    notes: Option<PathBuf>,

    #[cfg(target_os = "linux")]
    #[arg(
        long,
        requires_all = ["log", "command"],
        conflicts_with_all = ["notes", "orders"],
        help = "Run COMMAND on a pseudo-terminal it controls, in a 1280x720 window that types keys into it like a terminal emulator. Prints the command's output. SIGUSR1 types Ctrl+C as the local keyboard would"
    )]
    terminal: bool,

    #[cfg(target_os = "linux")]
    #[arg(last = true, value_name = "COMMAND", requires = "terminal")]
    command: Vec<std::ffi::OsString>,

    #[cfg(target_os = "linux")]
    #[arg(
        long,
        value_name = "X,Y,W,H",
        value_parser = parse_rect,
        conflicts_with_all = ["decoy", "notes", "terminal", "orders"],
        help = "Paint a bright magenta password box at client-relative X,Y,W,H and expose it over AT-SPI2 on $DBUS_SESSION_BUS_ADDRESS"
    )]
    a11y_password_rect: Option<(i32, i32, u32, u32)>,

    #[cfg(target_os = "linux")]
    #[command(flatten)]
    orders: orders::Options,
}

#[derive(Debug)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
enum UserEvent {
    Marker(u64),
    Exited(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Backend {
    Auto,
    X11,
    Wayland,
}

struct Graphics {
    window: Rc<Window>,
    surface: Surface<Rc<Window>, Rc<Window>>,
}

struct Lab {
    #[cfg(target_os = "linux")]
    orders: Option<orders::Orders>,
    #[cfg(target_os = "linux")]
    notes: Option<opendyv_lab::notes::Notes>,
    #[cfg(target_os = "linux")]
    terminal: Option<terminal::Terminal>,
    #[cfg(target_os = "linux")]
    a11y_password_rect: Option<(i32, i32, u32, u32)>,
    #[cfg(target_os = "linux")]
    a11y_password: Option<a11y_password::A11yPasswordServer>,
    exit_code: Option<i32>,
    invert: bool,
    flip_channel: Option<Channel>,
    decoy: bool,
    windowed: bool,
    title: String,
    #[cfg(target_os = "linux")]
    app_id: Option<String>,
    size: (u32, u32),
    position: Option<(i32, i32)>,
    undecorated: bool,
    always_on_top: bool,
    started: Instant,
    log_path: Option<PathBuf>,
    log: Box<dyn Write>,
    graphics: Option<Graphics>,
    cursor: Option<(f64, f64)>,
    pointer_inside: bool,
    buttons_held: u32,
    focus_snapshot: bool,
    entering: bool,
    fullscreen_size: Option<PhysicalSize<u32>>,
    presented: Option<(u32, u32)>,
    modifiers: Option<Modifiers>,
    wheel_buttons: WheelButtons,
    redraw_interval: Option<Duration>,
    next_redraw: Option<Instant>,
    pending_markers: Vec<u64>,
    ready_markers: Vec<u64>,
    failure: Option<anyhow::Error>,
}

impl Lab {
    fn new(args: &Args) -> Self {
        let redraw_interval = (args.redraw_ms > 0).then(|| Duration::from_millis(args.redraw_ms));
        let default_size = if args.decoy { (320, 220) } else { (1280, 720) };
        Self {
            #[cfg(target_os = "linux")]
            orders: None,
            #[cfg(target_os = "linux")]
            notes: None,
            #[cfg(target_os = "linux")]
            terminal: None,
            #[cfg(target_os = "linux")]
            a11y_password_rect: args.a11y_password_rect,
            #[cfg(target_os = "linux")]
            a11y_password: None,
            exit_code: None,
            invert: args.invert,
            flip_channel: args.flip_channel,
            decoy: args.decoy,
            #[cfg(target_os = "linux")]
            windowed: args.windowed || args.decoy || args.terminal,
            #[cfg(not(target_os = "linux"))]
            windowed: args.windowed || args.decoy,
            title: args.title.clone(),
            #[cfg(target_os = "linux")]
            app_id: args.app_id.clone(),
            size: args.size.unwrap_or(default_size),
            position: args.position,
            undecorated: args.undecorated,
            always_on_top: args.always_on_top,
            started: Instant::now(),
            log_path: args.log.clone(),
            log: Box::new(io::sink()),
            graphics: None,
            cursor: None,
            pointer_inside: false,
            buttons_held: 0,
            focus_snapshot: false,
            entering: false,
            fullscreen_size: None,
            presented: None,
            modifiers: None,
            wheel_buttons: WheelButtons::default(),
            redraw_interval,
            next_redraw: redraw_interval.map(|d| Instant::now() + d),
            pending_markers: Vec::new(),
            ready_markers: Vec::new(),
            failure: None,
        }
    }

    fn emit(&mut self, event: Event) -> Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(orders) = &mut self.orders
            && orders.handle(&event)?
        {
            self.graphics.as_ref().unwrap().window.request_redraw();
        }
        #[cfg(target_os = "linux")]
        if let Some(notes) = &mut self.notes
            && (self.presented == Some((1280, 720)) || matches!(event, Event::Modifiers(_)))
            && notes.handle(&event)?
        {
            self.graphics.as_ref().unwrap().window.request_redraw();
        }
        #[cfg(target_os = "linux")]
        if let Some(terminal) = &mut self.terminal {
            terminal.handle(&event)?;
        }
        let t_us = u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.log.write_all(Record { t_us, event }.to_line().as_bytes()).context("cannot write input log")
    }

    fn open_window(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let mut attributes = Window::default_attributes().with_title(self.title.clone());
        #[cfg(target_os = "linux")]
        if let Some(app_id) = &self.app_id {
            use winit::platform::wayland::WindowAttributesExtWayland;
            use winit::platform::x11::WindowAttributesExtX11;
            attributes = WindowAttributesExtWayland::with_name(attributes, app_id.clone(), "");
            attributes = WindowAttributesExtX11::with_name(attributes, app_id.clone(), app_id.clone());
        }
        if self.undecorated {
            attributes = attributes.with_decorations(false);
        }
        if self.always_on_top {
            attributes = attributes.with_window_level(WindowLevel::AlwaysOnTop);
        }
        if self.windowed {
            attributes = attributes.with_inner_size(LogicalSize::new(f64::from(self.size.0), f64::from(self.size.1)));
            if let Some((x, y)) = self.position {
                attributes = attributes.with_position(LogicalPosition::new(f64::from(x), f64::from(y)));
            }
        } else {
            let monitor = event_loop.primary_monitor().or_else(|| event_loop.available_monitors().next());
            if let Some(monitor) = &monitor {
                attributes = attributes.with_inner_size(monitor.size()).with_position(monitor.position());
                self.fullscreen_size = Some(monitor.size());
            }
            attributes = attributes.with_fullscreen(Some(Fullscreen::Borderless(monitor)));
        }
        let window = Rc::new(event_loop.create_window(attributes).context("cannot create window")?);
        #[cfg(target_os = "linux")]
        let interactive = self.orders.is_some();
        #[cfg(not(target_os = "linux"))]
        let interactive = false;
        window.set_cursor_visible(interactive);
        let context = Context::new(window.clone()).map_err(|e| anyhow!("cannot open display for drawing: {e}"))?;
        let surface = Surface::new(&context, window.clone()).map_err(|e| anyhow!("cannot create surface: {e}"))?;
        self.log = open_log(self.log_path.as_deref())?;
        #[cfg(target_os = "linux")]
        if let Some(a11y) = &self.a11y_password
            && let Ok(pos) = window.inner_position()
        {
            a11y.set_origin(pos.x, pos.y);
        }
        window.request_redraw();
        self.graphics = Some(Graphics { window, surface });
        Ok(())
    }

    fn redraw(&mut self) -> Result<()> {
        let Some(graphics) = self.graphics.as_mut() else { return Ok(()) };
        #[cfg(target_os = "linux")]
        if let Some(a11y) = &self.a11y_password
            && let Ok(pos) = graphics.window.inner_position()
        {
            a11y.set_origin(pos.x, pos.y);
        }
        let size = graphics.window.inner_size();
        let (Some(width), Some(height)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return Ok(());
        };
        graphics.surface.resize(width, height).map_err(|e| anyhow!("cannot resize surface: {e}"))?;
        let mut buffer = graphics.surface.buffer_mut().map_err(|e| anyhow!("cannot map surface: {e}"))?;
        let ready = if self.decoy {
            buffer.fill(MAGENTA.to_xrgb());
            true
        } else {
            #[cfg(target_os = "linux")]
            let a11y_rect = self.a11y_password_rect;
            #[cfg(not(target_os = "linux"))]
            let a11y_rect: Option<(i32, i32, u32, u32)> = None;
            if let Some((rx, ry, rw, rh)) = a11y_rect {
                // Neutral dark form background so the bright-magenta password field is the only
                // magenta source and its border never chroma-aliases red+blue against the desktop
                // fiducial grid underneath.
                buffer.fill(opendyv_lab::fiducial::Rgb::new(32, 32, 32).to_xrgb());
                let x0 = rx.max(0).min(size.width as i32) as u32;
                let y0 = ry.max(0).min(size.height as i32) as u32;
                let x1 = rx.saturating_add(rw as i32).max(0).min(size.width as i32) as u32;
                let y1 = ry.saturating_add(rh as i32).max(0).min(size.height as i32) as u32;
                let magenta = MAGENTA.to_xrgb();
                for y in y0..y1 {
                    let row = (y as usize) * (size.width as usize);
                    for x in x0..x1 {
                        buffer[row + x as usize] = magenta;
                    }
                }
                true
            } else {
                let pattern = Pattern::new(size.width, size.height);
                match pattern {
                    Some(pattern) if self.invert => pattern.inverted().fill_xrgb(&mut buffer),
                    Some(pattern) => {
                        self.flip_channel.map_or(pattern, |c| pattern.flip_channel(c)).fill_xrgb(&mut buffer)
                    }
                    None => buffer.fill(0),
                }
                #[cfg(target_os = "linux")]
                if let Some(orders) = &self.orders
                    && size == PhysicalSize::new(1280, 720)
                {
                    orders.draw(&mut buffer);
                }
                #[cfg(target_os = "linux")]
                if let Some(notes) = &self.notes
                    && size == PhysicalSize::new(1280, 720)
                {
                    notes.draw(&mut buffer);
                }
                pattern.is_some()
            }
        };
        buffer.present().map_err(|e| anyhow!("cannot present frame: {e}"))?;
        let scale = graphics.window.scale_factor();
        let covers_display = self
            .fullscreen_size
            .is_none_or(|target| target == size || (target.width == size.height && target.height == size.width));
        if ready && covers_display && self.presented != Some((size.width, size.height)) {
            self.presented = Some((size.width, size.height));
            self.emit(Event::Presented { width: size.width, height: size.height, scale })?;
        }
        Ok(())
    }

    fn handle(&mut self, event_loop: &ActiveEventLoop, event: WindowEvent) -> Result<()> {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(_) => {
                if let Some(graphics) = &self.graphics {
                    #[cfg(target_os = "linux")]
                    if let Some(a11y) = &self.a11y_password
                        && let Ok(pos) = graphics.window.inner_position()
                    {
                        a11y.set_origin(pos.x, pos.y);
                    }
                    graphics.window.request_redraw();
                }
            }
            WindowEvent::Moved(_) => {
                #[cfg(target_os = "linux")]
                if let (Some(a11y), Some(graphics)) = (&self.a11y_password, &self.graphics)
                    && let Ok(pos) = graphics.window.inner_position()
                {
                    a11y.set_origin(pos.x, pos.y);
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                self.cursor = None;
                if let Some(graphics) = &self.graphics {
                    graphics.window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                self.redraw()?;
                self.ready_markers.append(&mut self.pending_markers);
            }
            WindowEvent::CursorEntered { .. } => {
                self.pointer_inside = true;
                self.entering = true;
            }
            WindowEvent::CursorLeft { .. } => self.pointer_inside = false,
            WindowEvent::Focused(focused) => {
                #[cfg(target_os = "linux")]
                if let Some(a11y) = &self.a11y_password {
                    a11y.set_focused(focused);
                }
                if focused {
                    self.buttons_held = 0;
                    self.focus_snapshot = true;
                }
            }
            WindowEvent::CursorMoved { .. } if std::mem::take(&mut self.focus_snapshot) && !self.pointer_inside => {}
            WindowEvent::CursorMoved { .. } if !self.pointer_inside && self.buttons_held == 0 => {}
            WindowEvent::CursorMoved { position, .. } => {
                let (x, y) = (position.x, position.y);
                let moved = self.cursor.replace((x, y)) != Some((x, y));
                if std::mem::take(&mut self.entering) {
                    self.emit(Event::Enter { x, y })?;
                } else if moved {
                    self.emit(Event::Motion { x, y })?;
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                self.buttons_held = match state {
                    ElementState::Pressed => self.buttons_held + 1,
                    ElementState::Released => self.buttons_held.saturating_sub(1),
                };
                let (x, y) = self.cursor.unzip();
                self.emit(Event::Button { button: button.into(), pressed: record::pressed(state), x, y })?;
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if self.wheel_buttons.keep(delta) {
                    self.emit(record::scroll(delta, self.cursor))?;
                }
            }
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => self.emit(Event::Key {
                key: record::key_name(&event.logical_key),
                code: record::code_name(event.physical_key),
                text: event.text.map(|text| text.to_string()),
                pressed: record::pressed(event.state),
                repeat: event.repeat,
            })?,
            WindowEvent::ModifiersChanged(modifiers) => {
                let modifiers = Modifiers::from(modifiers.state());
                if self.modifiers.replace(modifiers) != Some(modifiers) {
                    self.emit(Event::Modifiers(modifiers))?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn fail(&mut self, event_loop: &ActiveEventLoop, error: anyhow::Error) {
        self.failure.get_or_insert(error);
        event_loop.exit();
    }
}

impl ApplicationHandler<UserEvent> for Lab {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.graphics.is_none()
            && let Err(error) = self.open_window(event_loop)
        {
            self.fail(event_loop, error);
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        let marker_id = match event {
            UserEvent::Marker(id) => id,
            UserEvent::Exited(code) => {
                self.exit_code = Some(code);
                event_loop.exit();
                return;
            }
        };
        if let Some(graphics) = &self.graphics {
            // On X11, `outer_position()` performs a synchronous server round-trip that pulls any
            // already-dispatched input events into winit's queue; requesting a redraw then orders
            // the marker record strictly after those events are dispatched and logged.
            let _ = graphics.window.outer_position();
            self.pending_markers.push(marker_id);
            graphics.window.request_redraw();
        } else {
            self.ready_markers.push(marker_id);
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if let Err(error) = self.handle(event_loop, event) {
            self.fail(event_loop, error);
        }
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        if let DeviceEvent::Button { button, state } = event
            && (self.pointer_inside || self.buttons_held > 0)
        {
            self.wheel_buttons.raw_button(button, record::pressed(state));
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        for id in std::mem::take(&mut self.ready_markers) {
            if let Err(error) = self.emit(Event::Marker { id }) {
                self.fail(event_loop, error);
                return;
            }
        }
        if let Err(error) = self.log.flush() {
            self.fail(event_loop, anyhow::Error::new(error).context("cannot flush input log"));
            return;
        }
        #[cfg(target_os = "linux")]
        if let (Some(orders), Some(graphics)) = (&self.orders, &self.graphics) {
            orders.observe(&graphics.window);
            event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(10)));
        }
        if let (Some(interval), Some(graphics)) = (self.redraw_interval, self.graphics.as_ref()) {
            let now = Instant::now();
            let due = self.next_redraw.get_or_insert_with(|| now + interval);
            if now >= *due {
                graphics.window.request_redraw();
                *due = now + interval;
            }
            event_loop.set_control_flow(ControlFlow::WaitUntil(*due));
        }
    }
}

fn open_log(path: Option<&Path>) -> Result<Box<dyn Write>> {
    let Some(path) = path.filter(|path| path.as_os_str() != "-") else {
        return Ok(Box::new(BufWriter::new(io::stdout())));
    };
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options
        .open(path)
        .with_context(|| format!("cannot create log file {} (it must not exist yet)", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if file.metadata()?.permissions().mode() & 0o777 != 0o600 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .with_context(|| format!("cannot set mode 0600 on log file {}", path.display()))?;
        }
    }
    Ok(Box::new(BufWriter::new(file)))
}

#[cfg(unix)]
struct BarrierServer {
    path: PathBuf,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl BarrierServer {
    fn bind_socket(path: &Path) -> Result<std::os::unix::net::UnixListener> {
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::net::UnixListener;

        let listener = UnixListener::bind(path)
            .with_context(|| format!("cannot bind barrier socket {} (it must not exist yet)", path.display()))?;
        if let Err(err) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("cannot set mode 0600 on barrier socket {}", path.display()))
            .and_then(|()| listener.set_nonblocking(true).context("cannot make barrier socket non-blocking"))
        {
            let _ = std::fs::remove_file(path);
            return Err(err);
        }
        Ok(listener)
    }

    fn start(path: PathBuf, proxy: EventLoopProxy<UserEvent>) -> Result<Self> {
        use std::io::BufRead as _;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = Self::bind_socket(&path)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let thread = match std::thread::Builder::new()
            .name("lab-barrier".into())
            .spawn(move || {
                while !stop_flag.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                            let mut line = String::new();
                            let ok = io::BufReader::new(&stream)
                                .read_line(&mut line)
                                .ok()
                                .and_then(|_| line.trim().parse::<u64>().ok())
                                .is_some_and(|id| proxy.send_event(UserEvent::Marker(id)).is_ok());
                            let _ = stream.write_all(if ok { b"ok\n" } else { b"err\n" });
                            let _ = stream.flush();
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })
            .context("cannot spawn barrier socket thread")
        {
            Ok(thread) => thread,
            Err(err) => {
                let _ = std::fs::remove_file(&path);
                return Err(err);
            }
        };

        Ok(Self { path, stop, thread: Some(thread) })
    }
}

#[cfg(unix)]
impl Drop for BarrierServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(not(unix))]
struct BarrierServer;

#[cfg(not(unix))]
impl BarrierServer {
    fn start(_path: PathBuf, _proxy: EventLoopProxy<UserEvent>) -> Result<Self> {
        anyhow::bail!("--barrier-sock is only supported on Unix")
    }
}

#[cfg(target_os = "linux")]
fn event_loop(backend: Backend) -> Result<EventLoop<UserEvent>> {
    use winit::platform::wayland::EventLoopBuilderExtWayland;
    use winit::platform::x11::EventLoopBuilderExtX11;

    let mut builder = EventLoop::<UserEvent>::with_user_event();
    match backend {
        Backend::Auto => &mut builder,
        Backend::X11 => builder.with_x11(),
        Backend::Wayland => builder.with_wayland(),
    };
    builder.build().with_context(|| format!("cannot connect to a display ({backend:?} backend)"))
}

#[cfg(not(target_os = "linux"))]
fn event_loop(backend: Backend) -> Result<EventLoop<UserEvent>> {
    if backend != Backend::Auto {
        anyhow::bail!("--backend {backend:?} is only supported on Linux");
    }
    EventLoop::<UserEvent>::with_user_event().build().context("cannot create the event loop")
}

fn parse_size(raw: &str) -> Result<(u32, u32), String> {
    let (w, h) = raw.split_once(['x', 'X']).ok_or_else(|| "expected WxH (e.g. 320x220)".to_string())?;
    let w: u32 = w.parse().map_err(|_| format!("invalid width in {raw:?}"))?;
    let h: u32 = h.parse().map_err(|_| format!("invalid height in {raw:?}"))?;
    if w == 0 || h == 0 {
        return Err("width and height must be non-zero".to_string());
    }
    Ok((w, h))
}

fn parse_position(raw: &str) -> Result<(i32, i32), String> {
    let (x, y) = raw.split_once(',').ok_or_else(|| "expected X,Y (e.g. 240,144)".to_string())?;
    let x: i32 = x.parse().map_err(|_| format!("invalid X coordinate in {raw:?}"))?;
    let y: i32 = y.parse().map_err(|_| format!("invalid Y coordinate in {raw:?}"))?;
    Ok((x, y))
}

#[cfg(target_os = "linux")]
fn parse_rect(raw: &str) -> Result<(i32, i32, u32, u32), String> {
    let parts: Vec<&str> = raw.split(',').collect();
    let [x, y, w, h] = parts.as_slice() else {
        return Err("expected X,Y,W,H (e.g. 311,213,287,75)".to_string());
    };
    let x: i32 = x.parse().map_err(|_| format!("invalid X coordinate in {raw:?}"))?;
    let y: i32 = y.parse().map_err(|_| format!("invalid Y coordinate in {raw:?}"))?;
    let w: u32 = w.parse().map_err(|_| format!("invalid width in {raw:?}"))?;
    let h: u32 = h.parse().map_err(|_| format!("invalid height in {raw:?}"))?;
    if w == 0 || h == 0 {
        return Err("width and height must be non-zero".to_string());
    }
    Ok((x, y, w, h))
}

fn main() -> Result<()> {
    let args = Args::parse();
    let event_loop = event_loop(args.backend)?;
    let _barrier =
        args.barrier_sock.clone().map(|path| BarrierServer::start(path, event_loop.create_proxy())).transpose()?;
    let mut lab = Lab::new(&args);
    #[cfg(target_os = "linux")]
    {
        lab.orders = orders::Orders::open(args.orders)?;
        if let Some(path) = &args.notes {
            lab.notes = Some(opendyv_lab::notes::Notes::open(path)?);
            if lab.log_path.is_none() {
                let state = std::env::var_os("XDG_STATE_HOME").context("--notes needs --log or XDG_STATE_HOME")?;
                lab.log_path = Some(PathBuf::from(state).join("opendyv-lab-notes.jsonl"));
            }
        }
        if args.terminal {
            let proxy = event_loop.create_proxy();
            lab.terminal = Some(terminal::Terminal::spawn(&args.command, move |code| {
                let _ = proxy.send_event(UserEvent::Exited(code));
            })?);
        }
        if let Some(rect) = args.a11y_password_rect {
            lab.a11y_password = Some(a11y_password::A11yPasswordServer::start(rect)?);
        }
    }
    event_loop.set_control_flow(ControlFlow::Wait);
    event_loop.listen_device_events(DeviceEvents::Always);
    event_loop.run_app(&mut lab).context("event loop failed")?;
    lab.log.flush().context("cannot flush input log")?;
    if let Some(failure) = lab.failure {
        return Err(failure);
    }
    if let Some(code) = lab.exit_code {
        std::process::exit(code);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn cli_arguments_pass_clap_debug_assert() {
        Args::command().debug_assert();
    }

    #[cfg(unix)]
    #[test]
    fn barrier_socket_refuses_to_overwrite_existing_file() {
        let dir = std::env::temp_dir().join(format!(
            "opendyv-lab-barrier-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let existing = dir.join("existing.jsonl");
        std::fs::write(&existing, "keep-me\n").unwrap();

        let err = BarrierServer::bind_socket(&existing).unwrap_err();
        assert!(err.to_string().contains("must not exist yet"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "keep-me\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn size_and_position_parsers_validate_inputs() {
        assert_eq!(parse_size("315x213").unwrap(), (315, 213));
        assert_eq!(parse_size("640X360").unwrap(), (640, 360));
        assert!(parse_size("0x100").is_err());
        assert!(parse_size("320").is_err());
        assert_eq!(parse_position("243,147").unwrap(), (243, 147));
        assert_eq!(parse_position("-10,0").unwrap(), (-10, 0));
        assert!(parse_position("243").is_err());
        #[cfg(target_os = "linux")]
        {
            assert_eq!(parse_rect("311,213,287,75").unwrap(), (311, 213, 287, 75));
            assert!(parse_rect("311,213,0,75").is_err());
            assert!(parse_rect("311,213,287").is_err());
        }
    }
}
