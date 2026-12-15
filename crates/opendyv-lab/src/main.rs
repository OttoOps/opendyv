use std::fs::OpenOptions;
use std::io::{self, BufWriter, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
use clap::{Parser, ValueEnum};
use opendyv_lab::fiducial::Pattern;
use opendyv_lab::record::{self, Event, Modifiers, Record, WheelButtons};
use softbuffer::{Context, Surface};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::{DeviceEvent, DeviceId, ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, DeviceEvents, EventLoop};
use winit::window::{Fullscreen, Window, WindowId};

#[derive(Debug, Parser)]
#[command(name = "opendyv-lab", about = "Fiducial target window that logs every input event it receives as JSONL")]
struct Args {
    #[arg(
        long,
        env = "OPENDYV_LAB_LOG",
        help = "JSONL output path, created new with mode 0600; stdout when unset or \"-\""
    )]
    log: Option<PathBuf>,

    #[arg(long, help = "Open a 1280x720 window instead of going fullscreen")]
    windowed: bool,

    #[arg(long, value_enum, default_value_t = Backend::Auto, help = "Display server to connect to")]
    backend: Backend,

    #[arg(long, default_value_t = 0, help = "Optional periodic redraw interval in milliseconds (0 disables)")]
    redraw_ms: u64,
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
    windowed: bool,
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
    failure: Option<anyhow::Error>,
}

impl Lab {
    fn new(args: &Args) -> Self {
        let redraw_interval = (args.redraw_ms > 0).then(|| Duration::from_millis(args.redraw_ms));
        Self {
            windowed: args.windowed,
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
            failure: None,
        }
    }

    fn emit(&mut self, event: Event) -> Result<()> {
        let t_us = u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.log.write_all(Record { t_us, event }.to_line().as_bytes()).context("cannot write input log")
    }

    fn open_window(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let mut attributes = Window::default_attributes().with_title("opendyv-lab");
        if self.windowed {
            attributes = attributes.with_inner_size(LogicalSize::new(1280.0, 720.0));
        } else {
            let monitor = event_loop.primary_monitor().or_else(|| event_loop.available_monitors().next());
            if let Some(monitor) = &monitor {
                attributes = attributes.with_inner_size(monitor.size()).with_position(monitor.position());
                self.fullscreen_size = Some(monitor.size());
            }
            attributes = attributes.with_fullscreen(Some(Fullscreen::Borderless(monitor)));
        }
        let window = Rc::new(event_loop.create_window(attributes).context("cannot create window")?);
        window.set_cursor_visible(false);
        let context = Context::new(window.clone()).map_err(|e| anyhow!("cannot open display for drawing: {e}"))?;
        let surface = Surface::new(&context, window.clone()).map_err(|e| anyhow!("cannot create surface: {e}"))?;
        self.log = open_log(self.log_path.as_deref())?;
        window.request_redraw();
        self.graphics = Some(Graphics { window, surface });
        Ok(())
    }

    fn redraw(&mut self) -> Result<()> {
        let Some(graphics) = self.graphics.as_mut() else { return Ok(()) };
        let size = graphics.window.inner_size();
        let (Some(width), Some(height)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return Ok(());
        };
        graphics.surface.resize(width, height).map_err(|e| anyhow!("cannot resize surface: {e}"))?;
        let mut buffer = graphics.surface.buffer_mut().map_err(|e| anyhow!("cannot map surface: {e}"))?;
        let pattern = Pattern::new(size.width, size.height);
        match pattern {
            Some(pattern) => pattern.fill_xrgb(&mut buffer),
            None => buffer.fill(0),
        }
        buffer.present().map_err(|e| anyhow!("cannot present frame: {e}"))?;
        let scale = graphics.window.scale_factor();
        let covers_display = self
            .fullscreen_size
            .is_none_or(|target| target == size || (target.width == size.height && target.height == size.width));
        if pattern.is_some() && covers_display && self.presented != Some((size.width, size.height)) {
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
                    graphics.window.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                self.cursor = None;
                if let Some(graphics) = &self.graphics {
                    graphics.window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => self.redraw()?,
            WindowEvent::CursorEntered { .. } => {
                self.pointer_inside = true;
                self.entering = true;
            }
            WindowEvent::CursorLeft { .. } => self.pointer_inside = false,
            WindowEvent::Focused(true) => {
                self.buttons_held = 0;
                self.focus_snapshot = true;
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

impl ApplicationHandler for Lab {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.graphics.is_none()
            && let Err(error) = self.open_window(event_loop)
        {
            self.fail(event_loop, error);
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
        if let Err(error) = self.log.flush() {
            self.fail(event_loop, anyhow::Error::new(error).context("cannot flush input log"));
            return;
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
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))
        .with_context(|| format!("cannot set mode 0600 on log file {}", path.display()))?;
    Ok(Box::new(BufWriter::new(file)))
}

#[cfg(target_os = "linux")]
fn event_loop(backend: Backend) -> Result<EventLoop<()>> {
    use winit::platform::wayland::EventLoopBuilderExtWayland;
    use winit::platform::x11::EventLoopBuilderExtX11;

    let mut builder = EventLoop::builder();
    match backend {
        Backend::Auto => &mut builder,
        Backend::X11 => builder.with_x11(),
        Backend::Wayland => builder.with_wayland(),
    };
    builder.build().with_context(|| format!("cannot connect to a display ({backend:?} backend)"))
}

#[cfg(not(target_os = "linux"))]
fn event_loop(backend: Backend) -> Result<EventLoop<()>> {
    if backend != Backend::Auto {
        anyhow::bail!("--backend {backend:?} is only supported on Linux");
    }
    EventLoop::new().context("cannot create the event loop")
}

fn main() -> Result<()> {
    let args = Args::parse();
    let event_loop = event_loop(args.backend)?;
    let mut lab = Lab::new(&args);
    event_loop.set_control_flow(ControlFlow::Wait);
    event_loop.listen_device_events(DeviceEvents::Always);
    event_loop.run_app(&mut lab).context("event loop failed")?;
    lab.log.flush().context("cannot flush input log")?;
    lab.failure.map_or(Ok(()), Err)
}
