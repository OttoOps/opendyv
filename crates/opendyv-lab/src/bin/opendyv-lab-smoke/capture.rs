use std::fmt;

use anyhow::{Context as _, Result, bail, ensure};
use opendyv_lab::fiducial::{COLUMNS, Cell, Pattern, ROWS, Rgb};

const XWD_HEADER_FIELDS: usize = 25;
const XWD_COLOR_SIZE: usize = 12;
const XWD_VERSION: u32 = 7;
const XWD_ZPIXMAP: u32 = 2;
const TRUE_COLOR: u32 = 4;
const DIRECT_COLOR: u32 = 5;
const MISMATCH_EXAMPLES: usize = 5;

pub use opendyv_lab::fiducial::Frame;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comparison {
    pub checked: u64,
    pub mismatched: u64,
    pub examples: Vec<(u32, u32, Rgb, Rgb)>,
}

impl Comparison {
    pub fn matches(&self) -> bool {
        self.mismatched == 0
    }
}

impl fmt::Display for Comparison {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{} pixels match the fiducial", self.checked - self.mismatched, self.checked)?;
        for (x, y, expected, found) in &self.examples {
            write!(f, "; ({x}, {y}) expected {} found {}", hex(*expected), hex(*found))?;
        }
        Ok(())
    }
}

fn hex(color: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", color.r, color.g, color.b)
}

pub fn compare(frame: &Frame, pattern: &Pattern) -> Result<Comparison> {
    ensure!(
        (frame.width, frame.height) == (pattern.width(), pattern.height()),
        "capture is {}x{}, the fiducial is {}x{}",
        frame.width,
        frame.height,
        pattern.width(),
        pattern.height()
    );
    let mut comparison = Comparison { checked: 0, mismatched: 0, examples: Vec::new() };
    for y in 0..frame.height {
        for x in 0..frame.width {
            let expected = pattern.color_at(x, y).expect("the frame and the pattern have the same size");
            let found = frame.pixel(x, y);
            comparison.checked += 1;
            if found != expected {
                comparison.mismatched += 1;
                if comparison.examples.len() < MISMATCH_EXAMPLES {
                    comparison.examples.push((x, y, expected, found));
                }
            }
        }
    }
    Ok(comparison)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CellComparison {
    pub checked: u32,
    pub mismatched: u32,
    pub max_delta: u8,
    pub examples: Vec<(u32, u32, Rgb, Rgb, u8)>,
}

impl CellComparison {
    pub fn matches(&self) -> bool {
        self.mismatched == 0
    }
}

impl fmt::Display for CellComparison {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}/{} fiducial cells match (max delta {})",
            self.checked - self.mismatched,
            self.checked,
            self.max_delta
        )?;
        for (col, row, expected, found, delta) in &self.examples {
            write!(f, "; cell ({col},{row}) expected {} found {} (delta {delta})", hex(*expected), hex(*found))?;
        }
        Ok(())
    }
}

/// Returns the mean color of a cell's interior, inset by 1/6 of its extent to avoid chroma-subsampling
/// and deblocking transitions along cell borders.
pub fn cell_mean(frame: &Frame, pattern: &Pattern, cell: Cell) -> Rgb {
    let bounds = pattern.cell_bounds(cell).expect("cell lies within COLUMNS x ROWS");
    let cell_w = bounds.right - bounds.left;
    let cell_h = bounds.bottom - bounds.top;
    let inset_x = if cell_w >= 4 { (cell_w / 6).max(1) } else { 0 };
    let inset_y = if cell_h >= 4 { (cell_h / 6).max(1) } else { 0 };
    let x0 = bounds.left + inset_x;
    let x1 = bounds.right.saturating_sub(inset_x).max(x0 + 1);
    let y0 = bounds.top + inset_y;
    let y1 = bounds.bottom.saturating_sub(inset_y).max(y0 + 1);

    let (mut r_sum, mut g_sum, mut b_sum, mut count) = (0u64, 0u64, 0u64, 0u64);
    for y in y0..y1 {
        for x in x0..x1 {
            let px = frame.pixel(x, y);
            r_sum += u64::from(px.r);
            g_sum += u64::from(px.g);
            b_sum += u64::from(px.b);
            count += 1;
        }
    }
    Rgb::new(
        ((r_sum + count / 2) / count) as u8,
        ((g_sum + count / 2) / count) as u8,
        ((b_sum + count / 2) / count) as u8,
    )
}

pub fn color_delta(a: Rgb, b: Rgb) -> u8 {
    a.r.abs_diff(b.r).max(a.g.abs_diff(b.g)).max(a.b.abs_diff(b.b))
}

/// Compares the interior mean color of every cell in a lossy (e.g. H.264 YUV420) frame against the
/// fiducial pattern, skipping the cells `skip` accepts.
pub fn compare_cells_except(
    frame: &Frame,
    pattern: &Pattern,
    max_channel_delta: u8,
    skip: impl Fn(Cell) -> bool,
) -> Result<CellComparison> {
    ensure!(
        (frame.width, frame.height) == (pattern.width(), pattern.height()),
        "capture is {}x{}, the fiducial is {}x{}",
        frame.width,
        frame.height,
        pattern.width(),
        pattern.height()
    );
    let mut comparison = CellComparison { checked: 0, mismatched: 0, max_delta: 0, examples: Vec::new() };
    for row in 0..ROWS {
        for column in 0..COLUMNS {
            let cell = Cell { column, row };
            if skip(cell) {
                continue;
            }
            let expected = pattern.cell_color(cell);
            let found = cell_mean(frame, pattern, cell);
            let delta = color_delta(found, expected);
            comparison.checked += 1;
            comparison.max_delta = comparison.max_delta.max(delta);
            if delta > max_channel_delta {
                comparison.mismatched += 1;
                if comparison.examples.len() < MISMATCH_EXAMPLES {
                    comparison.examples.push((column, row, expected, found, delta));
                }
            }
        }
    }
    Ok(comparison)
}

/// Compares the interior mean color of every cell in a lossy (e.g. H.264 YUV420) frame against the
/// fiducial pattern.
pub fn compare_cells_tolerant(frame: &Frame, pattern: &Pattern, max_channel_delta: u8) -> Result<CellComparison> {
    compare_cells_except(frame, pattern, max_channel_delta, |_| false)
}

pub fn parse_ppm(bytes: &[u8]) -> Result<Frame> {
    let mut fields = Vec::new();
    let mut at = 0;
    while fields.len() < 4 {
        while at < bytes.len() && (bytes[at].is_ascii_whitespace() || bytes[at] == b'#') {
            if bytes[at] == b'#' {
                while at < bytes.len() && bytes[at] != b'\n' {
                    at += 1;
                }
            } else {
                at += 1;
            }
        }
        let start = at;
        while at < bytes.len() && !bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        ensure!(start < at, "PPM header is truncated");
        fields.push(std::str::from_utf8(&bytes[start..at])?.to_owned());
    }
    ensure!(fields[0] == "P6", "not a binary PPM (magic {:?})", fields[0]);
    let width: u32 = fields[1].parse()?;
    let height: u32 = fields[2].parse()?;
    ensure!(fields[3] == "255", "PPM maxval {} is not 255", fields[3]);
    let data = bytes.get(at + 1..).unwrap_or_default();
    let needed = width as usize * height as usize * 3;
    ensure!(data.len() >= needed, "PPM pixel data is truncated ({} of {needed} bytes)", data.len());
    let pixels = data[..needed].as_chunks::<3>().0.iter().map(|&[r, g, b]| Rgb::new(r, g, b)).collect();
    Frame::new(width, height, pixels)
}

pub fn parse_png(bytes: &[u8]) -> Result<Frame> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info()?;
    let mut buffer = vec![0; reader.output_buffer_size().context("PNG is too large to decode")?];
    let info = reader.next_frame(&mut buffer)?;
    let channels = match info.color_type {
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        other => bail!("PNG color type {other:?} is not RGB or RGBA"),
    };
    let pixels = buffer[..info.line_size * info.height as usize]
        .chunks_exact(info.line_size)
        .flat_map(|line| line[..info.width as usize * channels].chunks_exact(channels))
        .map(|pixel| Rgb::new(pixel[0], pixel[1], pixel[2]))
        .collect();
    Frame::new(info.width, info.height, pixels)
}

struct Channel {
    shift: u32,
    max: u32,
}

impl Channel {
    fn new(mask: u32) -> Result<Self> {
        ensure!(mask != 0, "XWD color mask is empty");
        let shift = mask.trailing_zeros();
        let max = mask >> shift;
        ensure!(max & (max + 1) == 0, "XWD color mask {mask:#x} is not contiguous");
        Ok(Self { shift, max })
    }

    fn extract(&self, pixel: u32) -> u8 {
        let value = (pixel >> self.shift) & self.max;
        ((value * 255 + self.max / 2) / self.max) as u8
    }
}

pub fn parse_xwd(bytes: &[u8]) -> Result<Frame> {
    ensure!(bytes.len() >= XWD_HEADER_FIELDS * 4, "XWD header is truncated");
    let field = |index: usize| u32::from_be_bytes(bytes[index * 4..index * 4 + 4].try_into().unwrap());
    let header_size = field(0) as usize;
    ensure!(field(1) == XWD_VERSION, "XWD file version {} is not {XWD_VERSION}", field(1));
    ensure!(field(2) == XWD_ZPIXMAP, "XWD pixmap format {} is not ZPixmap", field(2));
    let (width, height) = (field(4), field(5));
    let msb_first = field(7) == 1;
    let bits_per_pixel = field(11);
    let bytes_per_line = field(12) as usize;
    let visual = field(13);
    ensure!(visual == TRUE_COLOR || visual == DIRECT_COLOR, "XWD visual class {visual} is not TrueColor");
    let channels = [Channel::new(field(14))?, Channel::new(field(15))?, Channel::new(field(16))?];
    let colors = field(19) as usize;
    let bytes_per_pixel = match bits_per_pixel {
        24 => 3,
        32 => 4,
        other => bail!("XWD with {other} bits per pixel is not supported"),
    };
    ensure!(bytes_per_line >= width as usize * bytes_per_pixel, "XWD line is shorter than the image");
    let start = header_size + colors * XWD_COLOR_SIZE;
    let needed = bytes_per_line * height as usize;
    let data = bytes.get(start..).unwrap_or_default();
    ensure!(data.len() >= needed, "XWD pixel data is truncated ({} of {needed} bytes)", data.len());
    let mut pixels = Vec::with_capacity(width as usize * height as usize);
    for line in data[..needed].chunks_exact(bytes_per_line) {
        for raw in line[..width as usize * bytes_per_pixel].chunks_exact(bytes_per_pixel) {
            let pixel = if msb_first {
                raw.iter().fold(0u32, |acc, &byte| acc << 8 | u32::from(byte))
            } else {
                raw.iter().rev().fold(0u32, |acc, &byte| acc << 8 | u32::from(byte))
            };
            pixels.push(Rgb::new(channels[0].extract(pixel), channels[1].extract(pixel), channels[2].extract(pixel)));
        }
    }
    Frame::new(width, height, pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern_pixels(pattern: &Pattern) -> Vec<Rgb> {
        let mut buffer = vec![0; (pattern.width() * pattern.height()) as usize];
        pattern.fill_xrgb(&mut buffer);
        buffer.into_iter().map(Rgb::from_xrgb).collect()
    }

    fn ppm(width: u32, height: u32, pixels: &[Rgb]) -> Vec<u8> {
        let mut bytes = format!("P6\n# made by a test\n{width} {height}\n255\n").into_bytes();
        for pixel in pixels {
            bytes.extend([pixel.r, pixel.g, pixel.b]);
        }
        bytes
    }

    fn xwd(width: u32, height: u32, pixels: &[Rgb], msb_first: bool, pad: usize) -> Vec<u8> {
        let name = b"lab\0";
        let header_size = (XWD_HEADER_FIELDS * 4 + name.len()) as u32;
        let bytes_per_line = width * 4 + pad as u32;
        let colors = 2u32;
        let fields = [
            header_size,
            XWD_VERSION,
            XWD_ZPIXMAP,
            24,
            width,
            height,
            0,
            u32::from(msb_first),
            32,
            u32::from(msb_first),
            32,
            32,
            bytes_per_line,
            TRUE_COLOR,
            0xff0000,
            0x00ff00,
            0x0000ff,
            8,
            256,
            colors,
            width,
            height,
            0,
            0,
            0,
        ];
        let mut bytes: Vec<u8> = fields.iter().flat_map(|field| field.to_be_bytes()).collect();
        bytes.extend(name);
        bytes.extend(vec![0xee; colors as usize * XWD_COLOR_SIZE]);
        for line in pixels.chunks(width as usize) {
            for pixel in line {
                let value = pixel.to_xrgb() | 0xff00_0000;
                bytes.extend(if msb_first { value.to_be_bytes() } else { value.to_le_bytes() });
            }
            bytes.extend(vec![0xaa; pad]);
        }
        bytes
    }

    #[test]
    fn every_cell_distinguishes_each_ghost_from_its_siblings_and_the_outer_desktop() {
        use opendyv_lab::fiducial::Channel;

        let base = Pattern::new(64, 40).unwrap();
        let patterns = [
            base,
            base.inverted(),
            base.flip_channel(Channel::Red),
            base.flip_channel(Channel::Green),
            base.flip_channel(Channel::Blue),
        ];
        for (i, pattern) in patterns.iter().enumerate() {
            let mut pixels = vec![0; 64 * 40];
            pattern.fill_xrgb(&mut pixels);
            let frame = Frame::new(64, 40, pixels.into_iter().map(Rgb::from_xrgb).collect()).unwrap();
            for (j, expected) in patterns.iter().enumerate() {
                let comparison = compare_cells_tolerant(&frame, expected, crate::H264_CELL_TOLERANCE).unwrap();
                assert_eq!(comparison.mismatched, if i == j { 0 } else { COLUMNS * ROWS }, "{i} vs {j}");
            }
        }
    }

    #[test]
    fn a_ppm_of_the_pattern_matches_it() {
        let pattern = Pattern::new(64, 40).unwrap();
        let frame = parse_ppm(&ppm(64, 40, &pattern_pixels(&pattern))).unwrap();
        let comparison = compare(&frame, &pattern).unwrap();
        assert!(comparison.matches(), "{comparison}");
        assert_eq!(comparison.checked, 64 * 40);
    }

    fn png(width: u32, height: u32, pixels: &[Rgb], alpha: bool) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(if alpha { png::ColorType::Rgba } else { png::ColorType::Rgb });
        let data: Vec<u8> =
            pixels.iter().flat_map(|p| if alpha { vec![p.r, p.g, p.b, 255] } else { vec![p.r, p.g, p.b] }).collect();
        encoder.write_header().unwrap().write_image_data(&data).unwrap();
        bytes
    }

    #[test]
    fn a_png_of_the_pattern_matches_it_with_or_without_alpha() {
        let pattern = Pattern::new(48, 30).unwrap();
        for alpha in [false, true] {
            let frame = parse_png(&png(48, 30, &pattern_pixels(&pattern), alpha)).unwrap();
            let comparison = compare(&frame, &pattern).unwrap();
            assert!(comparison.matches(), "alpha={alpha}: {comparison}");
        }
        assert!(parse_png(b"\x89PNG\r\n\x1a\n").is_err());
    }

    #[test]
    fn an_xwd_of_the_pattern_matches_it_in_either_byte_order() {
        let pattern = Pattern::new(48, 30).unwrap();
        for msb_first in [false, true] {
            let frame = parse_xwd(&xwd(48, 30, &pattern_pixels(&pattern), msb_first, 8)).unwrap();
            let comparison = compare(&frame, &pattern).unwrap();
            assert!(comparison.matches(), "msb_first={msb_first}: {comparison}");
        }
    }

    #[test]
    fn a_changed_pixel_is_reported_with_its_position_and_colors() {
        let pattern = Pattern::new(32, 20).unwrap();
        let mut pixels = pattern_pixels(&pattern);
        pixels[3 * 32 + 5] = Rgb::new(1, 2, 3);
        let comparison = compare(&parse_ppm(&ppm(32, 20, &pixels)).unwrap(), &pattern).unwrap();
        assert_eq!(comparison.mismatched, 1);
        assert_eq!(comparison.examples, [(5, 3, pattern.color_at(5, 3).unwrap(), Rgb::new(1, 2, 3))]);
        assert!(comparison.to_string().contains("(5, 3) expected"));
    }

    #[test]
    fn a_capture_of_another_size_is_refused() {
        let pattern = Pattern::new(32, 20).unwrap();
        let frame = parse_ppm(&ppm(16, 10, &vec![Rgb::BLACK; 160])).unwrap();
        assert!(compare(&frame, &pattern).unwrap_err().to_string().contains("capture is 16x10"));
    }

    #[test]
    fn truncated_or_foreign_images_are_errors() {
        assert!(parse_ppm(b"P3\n1 1\n255\n0 0 0").is_err());
        assert!(parse_ppm(b"P6\n2 2\n255\n\x00\x00\x00").is_err());
        assert!(parse_ppm(b"P6\n2 2\n65535\n").is_err());
        let mut bytes = xwd(4, 4, &[Rgb::BLACK; 16], false, 0);
        bytes.truncate(bytes.len() - 1);
        assert!(parse_xwd(&bytes).is_err());
        assert!(parse_xwd(&bytes[..20]).is_err());
    }

    #[test]
    fn tolerant_cell_comparison_accepts_small_lossy_drift_and_rejects_wrong_cells() {
        let pattern = Pattern::new(160, 100).unwrap();
        let mut pixels = pattern_pixels(&pattern);
        for px in &mut pixels {
            px.r = if px.r > 128 { px.r - 10 } else { px.r + 10 };
            px.g = if px.g > 128 { px.g - 8 } else { px.g + 8 };
        }
        let drifted = Frame::new(160, 100, pixels.clone()).unwrap();
        let ok = compare_cells_tolerant(&drifted, &pattern, 24).unwrap();
        assert!(ok.matches(), "{ok}");
        assert_eq!(ok.checked, COLUMNS * ROWS);
        assert_eq!(ok.max_delta, 10);

        // Corrupt the interior of cell (2, 0) (normally RED -> make it BLUE).
        let bounds = pattern.cell_bounds(Cell { column: 2, row: 0 }).unwrap();
        for y in bounds.top..bounds.bottom {
            for x in bounds.left..bounds.right {
                pixels[(y * 160 + x) as usize] = Rgb::BLUE;
            }
        }
        let broken = Frame::new(160, 100, pixels).unwrap();
        let fail = compare_cells_tolerant(&broken, &pattern, 24).unwrap();
        assert_eq!(fail.mismatched, 1);
        assert_eq!(fail.examples[0].0, 2);
        assert_eq!(fail.examples[0].1, 0);
    }
}
