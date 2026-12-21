use std::fmt;

use anyhow::{Result, ensure};
use openh264::decoder::DecodedYUV;
use openh264::formats::YUVSource;

pub const COLUMNS: u32 = 16;
pub const ROWS: u32 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const BLACK: Rgb = Rgb::new(0, 0, 0);
    pub const WHITE: Rgb = Rgb::new(255, 255, 255);
    pub const RED: Rgb = Rgb::new(255, 0, 0);
    pub const GREEN: Rgb = Rgb::new(0, 255, 0);
    pub const BLUE: Rgb = Rgb::new(0, 0, 255);
    pub const YELLOW: Rgb = Rgb::new(255, 255, 0);

    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub const fn to_xrgb(self) -> u32 {
        (self.r as u32) << 16 | (self.g as u32) << 8 | self.b as u32
    }

    pub const fn from_xrgb(pixel: u32) -> Self {
        Self::new((pixel >> 16) as u8, (pixel >> 8) as u8, pixel as u8)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pixels: Vec<[u8; 3]>,
}

impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Frame").field("width", &self.width).field("height", &self.height).finish_non_exhaustive()
    }
}

impl Frame {
    pub fn new(width: u32, height: u32, pixels: Vec<Rgb>) -> Result<Self> {
        ensure!(pixels.len() == width as usize * height as usize, "frame has the wrong number of pixels");
        Ok(Self { width, height, pixels: pixels.into_iter().map(|p| [p.r, p.g, p.b]).collect() })
    }

    pub fn from_yuv(picture: &DecodedYUV<'_>) -> Self {
        let (width, height) = picture.dimensions();
        let mut pixels = vec![[0; 3]; width * height];
        picture.write_rgb8(pixels.as_flattened_mut());
        Self { width: width as u32, height: height as u32, pixels }
    }

    pub fn pixel(&self, x: u32, y: u32) -> Rgb {
        let [r, g, b] = self.pixels[y as usize * self.width as usize + x as usize];
        Rgb::new(r, g, b)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub column: u32,
    pub row: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

impl Bounds {
    pub fn contains(&self, x: u32, y: u32) -> bool {
        (self.left..self.right).contains(&x) && (self.top..self.bottom).contains(&y)
    }

    pub fn center(&self) -> (u32, u32) {
        ((self.left + self.right) / 2, (self.top + self.bottom) / 2)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Channel {
    Red,
    Green,
    Blue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pattern {
    mask: Rgb,
    width: u32,
    height: u32,
}

impl Pattern {
    pub fn new(width: u32, height: u32) -> Option<Self> {
        (width >= COLUMNS && height >= ROWS).then_some(Self { width, height, mask: Rgb::BLACK })
    }

    pub fn inverted(self) -> Self {
        Self { mask: Rgb::new(!self.mask.r, !self.mask.g, !self.mask.b), ..self }
    }

    pub fn flip_channel(mut self, channel: Channel) -> Self {
        let value = match channel {
            Channel::Red => &mut self.mask.r,
            Channel::Green => &mut self.mask.g,
            Channel::Blue => &mut self.mask.b,
        };
        *value = !*value;
        self
    }

    pub fn cell_color(&self, cell: Cell) -> Rgb {
        let rgb = cell_color(cell);
        Rgb::new(rgb.r ^ self.mask.r, rgb.g ^ self.mask.g, rgb.b ^ self.mask.b)
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn cell_at(&self, x: u32, y: u32) -> Option<Cell> {
        (x < self.width && y < self.height)
            .then(|| Cell { column: scale_down(x, COLUMNS, self.width), row: scale_down(y, ROWS, self.height) })
    }

    pub fn cell_bounds(&self, cell: Cell) -> Option<Bounds> {
        (cell.column < COLUMNS && cell.row < ROWS).then(|| Bounds {
            left: cell_start(cell.column, self.width, COLUMNS),
            top: cell_start(cell.row, self.height, ROWS),
            right: cell_start(cell.column + 1, self.width, COLUMNS),
            bottom: cell_start(cell.row + 1, self.height, ROWS),
        })
    }

    pub fn color_at(&self, x: u32, y: u32) -> Option<Rgb> {
        self.cell_at(x, y).map(|cell| self.cell_color(cell))
    }

    pub fn fill_xrgb(&self, buffer: &mut [u32]) {
        let width = self.width as usize;
        assert_eq!(buffer.len(), width * self.height as usize, "buffer does not match the pattern size");
        let columns: Vec<u32> = (0..self.width).map(|x| scale_down(x, COLUMNS, self.width)).collect();
        for (y, line) in buffer.chunks_exact_mut(width).enumerate() {
            let row = scale_down(y as u32, ROWS, self.height);
            for (pixel, &column) in line.iter_mut().zip(&columns) {
                *pixel = self.cell_color(Cell { column, row }).to_xrgb();
            }
        }
    }
}

pub fn cell_color(cell: Cell) -> Rgb {
    let last_column = cell.column == COLUMNS - 1;
    let last_row = cell.row == ROWS - 1;
    let edge_column = cell.column == 0 || last_column;
    let edge_row = cell.row == 0 || last_row;
    if edge_column && edge_row {
        return Rgb::WHITE;
    }
    if (cell.column + cell.row) % 2 == 1 {
        return Rgb::BLACK;
    }
    match (cell.column < COLUMNS / 2, cell.row < ROWS / 2) {
        (true, true) => Rgb::RED,
        (false, true) => Rgb::GREEN,
        (true, false) => Rgb::BLUE,
        (false, false) => Rgb::YELLOW,
    }
}

fn scale_down(position: u32, cells: u32, extent: u32) -> u32 {
    (u64::from(position) * u64::from(cells) / u64::from(extent)) as u32
}

fn cell_start(index: u32, extent: u32, cells: u32) -> u32 {
    (u64::from(index) * u64::from(extent)).div_ceil(u64::from(cells)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESOLUTIONS: [(u32, u32); 5] = [(1280, 720), (1920, 1080), (1366, 768), (1024, 768), (37, 23)];

    #[test]
    fn rejects_sizes_smaller_than_the_grid() {
        assert_eq!(Pattern::new(0, 720), None);
        assert_eq!(Pattern::new(1280, 0), None);
        assert_eq!(Pattern::new(COLUMNS - 1, ROWS), None);
        assert_eq!(Pattern::new(COLUMNS, ROWS - 1), None);
        assert!(Pattern::new(COLUMNS, ROWS).is_some());
    }

    #[test]
    fn cells_are_even_divisions_at_common_resolutions() {
        let pattern = Pattern::new(1280, 720).unwrap();
        assert_eq!(
            pattern.cell_bounds(Cell { column: 3, row: 2 }),
            Some(Bounds { left: 240, top: 144, right: 320, bottom: 216 })
        );
        assert_eq!(pattern.cell_at(79, 71), Some(Cell { column: 0, row: 0 }));
        assert_eq!(pattern.cell_at(80, 72), Some(Cell { column: 1, row: 1 }));
        assert_eq!(pattern.cell_at(1279, 719), Some(Cell { column: 15, row: 9 }));

        let pattern = Pattern::new(1920, 1080).unwrap();
        assert_eq!(
            pattern.cell_bounds(Cell { column: 15, row: 9 }),
            Some(Bounds { left: 1800, top: 972, right: 1920, bottom: 1080 })
        );
    }

    #[test]
    fn cells_tile_every_resolution_without_gaps_or_overlap() {
        for (width, height) in RESOLUTIONS {
            let pattern = Pattern::new(width, height).unwrap();
            for column in 0..COLUMNS {
                let bounds = pattern.cell_bounds(Cell { column, row: 0 }).unwrap();
                assert!(bounds.left < bounds.right, "{width}x{height} column {column} is empty");
                let next = pattern.cell_bounds(Cell { column: column + 1, row: 0 });
                assert_eq!(next.map(|n| n.left).unwrap_or(width), bounds.right);
            }
            for row in 0..ROWS {
                let bounds = pattern.cell_bounds(Cell { column: 0, row }).unwrap();
                assert!(bounds.top < bounds.bottom, "{width}x{height} row {row} is empty");
                let next = pattern.cell_bounds(Cell { column: 0, row: row + 1 });
                assert_eq!(next.map(|n| n.top).unwrap_or(height), bounds.bottom);
            }
        }
    }

    #[test]
    fn every_pixel_lies_in_the_bounds_of_its_cell() {
        for (width, height) in RESOLUTIONS {
            let pattern = Pattern::new(width, height).unwrap();
            for x in 0..width {
                let cell = pattern.cell_at(x, 0).unwrap();
                assert!(pattern.cell_bounds(cell).unwrap().contains(x, 0), "{width}x{height} x={x}");
            }
            for y in 0..height {
                let cell = pattern.cell_at(0, y).unwrap();
                assert!(pattern.cell_bounds(cell).unwrap().contains(0, y), "{width}x{height} y={y}");
            }
        }
    }

    #[test]
    fn out_of_range_lookups_return_none() {
        let pattern = Pattern::new(1280, 720).unwrap();
        assert_eq!(pattern.cell_at(1280, 0), None);
        assert_eq!(pattern.cell_at(0, 720), None);
        assert_eq!(pattern.color_at(1280, 719), None);
        assert_eq!(pattern.cell_bounds(Cell { column: COLUMNS, row: 0 }), None);
        assert_eq!(pattern.cell_bounds(Cell { column: 0, row: ROWS }), None);
    }

    #[test]
    fn corners_are_white_and_quadrants_have_distinct_colors() {
        let pattern = Pattern::new(1280, 720).unwrap();
        for (x, y) in [(0, 0), (1279, 0), (0, 719), (1279, 719)] {
            assert_eq!(pattern.color_at(x, y), Some(Rgb::WHITE), "corner ({x}, {y})");
        }
        let center = |column, row| pattern.cell_bounds(Cell { column, row }).unwrap().center();
        let color = |(x, y)| pattern.color_at(x, y).unwrap();
        assert_eq!(color(center(2, 0)), Rgb::RED);
        assert_eq!(color(center(1, 0)), Rgb::BLACK);
        assert_eq!(color(center(14, 0)), Rgb::GREEN);
        assert_eq!(color(center(1, 9)), Rgb::BLUE);
        assert_eq!(color(center(13, 9)), Rgb::YELLOW);
        assert_eq!(color(center(7, 4)), Rgb::BLACK);
        assert_eq!(color(center(8, 4)), Rgb::GREEN);
        assert_eq!(color(center(7, 5)), Rgb::BLUE);
        assert_eq!(color(center(8, 5)), Rgb::BLACK);
        assert_eq!(color(center(9, 5)), Rgb::YELLOW);
    }

    #[test]
    fn pattern_is_not_symmetric_under_flips() {
        let pattern = Pattern::new(1280, 720).unwrap();
        let (w, h) = (pattern.width() - 1, pattern.height() - 1);
        let differs = |flip: &dyn Fn(u32, u32) -> (u32, u32)| {
            (0..ROWS).any(|row| {
                (0..COLUMNS).any(|column| {
                    let (x, y) = pattern.cell_bounds(Cell { column, row }).unwrap().center();
                    let (fx, fy) = flip(x, y);
                    pattern.color_at(x, y) != pattern.color_at(fx, fy)
                })
            })
        };
        assert!(differs(&|x, y| (w - x, y)));
        assert!(differs(&|x, y| (x, h - y)));
        assert!(differs(&|x, y| (w - x, h - y)));
    }

    #[test]
    fn fill_matches_color_at_for_every_pixel() {
        for (width, height) in [(37, 23), (160, 90), (1366, 768)] {
            let pattern = Pattern::new(width, height).unwrap();
            let mut buffer = vec![0; (width * height) as usize];
            pattern.fill_xrgb(&mut buffer);
            for y in 0..height {
                for x in 0..width {
                    let pixel = buffer[(y * width + x) as usize];
                    assert_eq!(Some(Rgb::from_xrgb(pixel)), pattern.color_at(x, y), "{width}x{height} ({x}, {y})");
                }
            }
        }
    }

    #[test]
    fn xrgb_round_trips() {
        let color = Rgb::new(0x12, 0x34, 0x56);
        assert_eq!(color.to_xrgb(), 0x0012_3456);
        assert_eq!(Rgb::from_xrgb(0xff12_3456), color);
    }
}
