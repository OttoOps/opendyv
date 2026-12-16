use ab_glyph::{Font, FontRef, PxScale, ScaleFont, point};

pub const WIDTH: usize = 1280;
pub const HEIGHT: usize = 720;

pub fn draw(buffer: &mut [u32], x: usize, y: usize, label: &str) {
    let font = FontRef::try_from_slice(epaint_default_fonts::HACK_REGULAR).unwrap();
    let scaled = font.as_scaled(PxScale::from(23.0));
    let mut pos = point(x as f32, y as f32 + scaled.ascent());
    for ch in label.chars() {
        let mut glyph = scaled.scaled_glyph(ch);
        glyph.position = pos;
        pos.x += scaled.h_advance(glyph.id);
        if pos.x > WIDTH as f32 {
            break;
        }
        if let Some(outline) = font.outline_glyph(glyph) {
            let bounds = outline.px_bounds();
            outline.draw(|dx, dy, coverage| {
                let x = bounds.min.x as usize + dx as usize;
                let y = bounds.min.y as usize + dy as usize;
                if coverage > 0.35 && x < WIDTH && y < HEIGHT {
                    buffer[WIDTH * y + x] = 0xffffff;
                }
            });
        }
    }
}
