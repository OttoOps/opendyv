use std::fs::{self, File};
use std::io::Write;
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ab_glyph::{Font, FontRef, PxScale, ScaleFont, point};
use anyhow::{Result, ensure};
use opendyv_lab::record::{Button, Event};
use opendyv_platform::list_displays_detailed;
use serde_json::json;
use winit::window::Window;

mod ownership;

#[derive(Debug, clap::Args)]
pub struct Options {
    #[arg(
        long,
        requires = "observer_port_file",
        conflicts_with_all = ["windowed", "invert", "redraw_ms"],
        help = "Fullscreen 1280x720 table of 1-10 unquoted order_id,quantity,status,notes rows. Save new CSVs alongside it."
    )]
    orders: Option<PathBuf>,
    #[arg(long, requires = "orders", help = "Publish the loopback observer port here (scope orders/main/table)")]
    observer_port_file: Option<PathBuf>,
    #[arg(long, default_value_t = 64, value_parser = clap::value_parser!(u32).range(0..=1040))]
    export_x: u32,
    #[arg(long, requires = "orders")]
    duplicate_export: bool,
}

#[derive(Clone, Copy)]
struct Control {
    name: &'static str,
    x: u32,
    y: u32,
    width: u32,
}

impl Control {
    const fn new(name: &'static str, x: u32, y: u32, width: u32) -> Self {
        Self { name, x, y, width }
    }
    fn contains(self, x: f64, y: f64) -> bool {
        (self.x as f64..(self.x + self.width) as f64).contains(&x) && (self.y as f64..(self.y + 48) as f64).contains(&y)
    }
}

const PATH: Control = Control::new("Filename", 96, 234, 1088);
const SAVE: Control = Control::new("Save", 944, 420, 240);
const COLUMNS: [&str; 3] = ["order_id", "quantity", "notes"];

pub struct Orders {
    rows: Vec<[String; 4]>,
    directory: PathBuf,
    export_x: u32,
    duplicate: bool,
    dialog: bool,
    path: String,
    selected: [bool; 3],
    listener: TcpListener,
}

impl Orders {
    pub fn open(options: Options) -> Result<Option<Self>> {
        let Some(source) = options.orders else { return Ok(None) };
        ensure!(source.is_file(), "orders requires a CSV file");
        let contents = fs::read_to_string(&source)?;
        let mut lines = contents.lines();
        ensure!(lines.next() == Some("order_id,quantity,status,notes"), "invalid orders header");
        let mut rows = vec![];
        for line in lines {
            let Ok(fields): Result<[String; 4], _> = line.split(',').map(String::from).collect::<Vec<_>>().try_into()
            else {
                anyhow::bail!("expected four order fields")
            };
            ensure!(
                !line.contains('"')
                    && !fields[0].is_empty()
                    && fields[1].parse::<u32>().is_ok()
                    && matches!(fields[2].as_str(), "open" | "closed"),
                "invalid order"
            );
            rows.push(fields);
        }
        ensure!((1..=10).contains(&rows.len()), "expected 1 to 10 orders");
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        writeln!(File::create_new(options.observer_port_file.unwrap())?, "{}", listener.local_addr()?.port())?;
        Ok(Some(Self {
            rows,
            directory: source.canonicalize()?.parent().unwrap().to_owned(),
            export_x: options.export_x,
            duplicate: options.duplicate_export,
            dialog: false,
            path: String::new(),
            selected: [true, true, false],
            listener,
        }))
    }

    fn ready(&self) -> bool {
        let path = Path::new(&self.path);
        path.parent() == Some(self.directory.as_path())
            && path.extension().is_some_and(|s| s == "csv")
            && self.selected.contains(&true)
    }

    fn controls(&self) -> Vec<Control> {
        if !self.dialog {
            let mut buttons = vec![Control::new("Export", self.export_x, 610, 240)];
            if self.duplicate {
                buttons.push(Control::new("Export", self.export_x, 540, 240));
            }
            return buttons;
        }
        let mut controls = vec![PATH];
        for (index, name) in COLUMNS.iter().enumerate() {
            controls.push(Control::new(name, 96 + index as u32 * 280, 320, 248));
        }
        if self.ready() {
            controls.push(SAVE);
        }
        controls
    }

    fn csv(&self) -> String {
        let mut csv = String::new();
        let mut row = |values: [&str; 3]| {
            let fields: Vec<_> =
                values.into_iter().zip(self.selected).filter_map(|(v, keep)| keep.then_some(v)).collect();
            csv.push_str(&fields.join(","));
            csv.push('\n');
        };
        row(COLUMNS);
        for [id, quantity, status, notes] in &self.rows {
            if status == "open" {
                row([id, quantity, notes]);
            }
        }
        csv
    }

    pub fn handle(&mut self, event: &Event) -> Result<bool> {
        let action = match event {
            Event::Button { button: Button::Left, pressed: false, x: Some(x), y: Some(y) } => {
                let Some(c) = self.controls().into_iter().find(|c| c.contains(*x, *y)) else { return Ok(false) };
                c.name
            }
            Event::Key { key, pressed: true, text, .. } => match key.as_str() {
                "F2" if !self.dialog => "Export",
                "Escape" => "Cancel",
                "Enter" if self.dialog && self.ready() => "Save",
                "Backspace" if self.dialog => {
                    self.path.pop();
                    return Ok(true);
                }
                _ if self.dialog => {
                    if let Some(t) = text
                        && !t.chars().any(char::is_control)
                    {
                        self.path.push_str(t);
                    }
                    return Ok(true);
                }
                _ => return Ok(false),
            },
            _ => return Ok(false),
        };
        match action {
            "Export" => {
                self.dialog = true;
                self.path.clear();
                self.selected = [true, true, false];
            }
            "Cancel" => self.dialog = false,
            "Save" => {
                File::options()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(&self.path)?
                    .write_all(self.csv().as_bytes())?;
                self.dialog = false;
            }
            name => {
                if let Some(i) = COLUMNS.iter().position(|&n| n == name) {
                    self.selected[i] = !self.selected[i];
                }
            }
        }
        Ok(true)
    }

    pub fn observe(&self, window: &Window) {
        if let Ok((mut stream, _)) = self.listener.accept()
            && let Ok(snapshot) = self.snapshot(window)
        {
            let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
            let _ = stream.write_all(snapshot.as_bytes());
        }
    }

    fn snapshot(&self, window: &Window) -> Result<String> {
        let discovery = list_displays_detailed()?;
        let display = discovery.primary_display()?;
        ensure!(
            discovery.displays.len() == 1
                && display.is_primary
                && (display.x, display.y, display.width, display.height) == (0, 0, 1280, 720)
                && window.inner_size() == winit::dpi::PhysicalSize::new(1280, 720)
                && window.scale_factor() == 1.0,
            "unexpected lab geometry"
        );
        let owner = ownership::hit_test(window)?;
        let controls: Vec<_> = self
            .controls()
            .into_iter()
            .map(|c| {
                let role = match c.name {
                    "Filename" => "textbox",
                    "Export" | "Save" => "button",
                    _ => "checkbox",
                };
                json!({"role":role,"name":c.name,"x":c.x,"y":c.y,"width":c.width,"height":48,
                "focused":role=="textbox" && window.has_focus(),
                "owns_center":owner(c.x+c.width/2,c.y+24)})
            })
            .collect();
        Ok(json!({"scope":"orders/main/table","display":display,"coordinate_space":discovery.coordinate_space,"controls":controls}).to_string())
    }

    pub fn draw(&self, buffer: &mut [u32]) {
        buffer.fill(0x102337);
        if self.dialog {
            text(buffer, 96, 120, "Export open orders    /    Enter to save    /    Esc to cancel");
            text(buffer, 96, 190, "New CSV path beside the orders file");
        } else {
            text(buffer, 64, 36, "Orders    /    F2 to export open orders");
            for (i, row) in std::iter::once(["Order ID", "Quantity", "Status", "Internal notes"])
                .chain(self.rows.iter().map(|r| r.each_ref().map(String::as_str)))
                .enumerate()
            {
                for (x, value) in [64, 350, 540, 740].into_iter().zip(row) {
                    text(buffer, x, 104 + i * 38, value);
                }
            }
        }
        for c in self.controls() {
            for y in c.y..c.y + 48 {
                let start = (y * 1280 + c.x) as usize;
                buffer[start..start + c.width as usize].fill(0x136960);
            }
            let label = match c.name {
                "Filename" => format!("{}|", self.path),
                name if let Some(i) = COLUMNS.iter().position(|&n| n == name) => {
                    format!("[{}] {name}", if self.selected[i] { "x" } else { " " })
                }
                name => name.to_string(),
            };
            text(buffer, c.x as usize + 16, c.y as usize + 12, &label);
        }
    }
}

fn text(buffer: &mut [u32], x: usize, y: usize, label: &str) {
    let font = FontRef::try_from_slice(epaint_default_fonts::HACK_REGULAR).unwrap();
    let scaled = font.as_scaled(PxScale::from(23.0));
    let mut pos = point(x as f32, y as f32 + scaled.ascent());
    for ch in label.chars() {
        let mut glyph = scaled.scaled_glyph(ch);
        glyph.position = pos;
        pos.x += scaled.h_advance(glyph.id);
        if pos.x > 1280.0 {
            break;
        }
        if let Some(outline) = font.outline_glyph(glyph) {
            let bounds = outline.px_bounds();
            outline.draw(|dx, dy, coverage| {
                let x = bounds.min.x as usize + dx as usize;
                let y = bounds.min.y as usize + dy as usize;
                if coverage > 0.35 && x < 1280 && y < 720 {
                    buffer[1280 * y + x] = 0xffffff;
                }
            });
        }
    }
}
