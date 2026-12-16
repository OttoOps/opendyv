use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};

use crate::fiducial::Rgb;
use crate::glyphs::{self, HEIGHT, WIDTH};
use crate::record::Event;

pub const BAND_HEIGHT: usize = 160;
pub const SEGMENTS: usize = 4;
const BACKGROUND: u32 = 0x1a1a1a;
const LINE_HEIGHT: usize = 34;

pub fn band(text: &str) -> [Rgb; SEGMENTS] {
    let hash = text
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3));
    let level = |index: usize| 40 + ((hash >> (index * 5)) & 3) as u8 * 60;
    std::array::from_fn(|segment| Rgb::new(level(segment * 3), level(segment * 3 + 1), level(segment * 3 + 2)))
}

pub fn render(text: &str, dirty: bool, buffer: &mut [u32]) {
    buffer.fill(BACKGROUND);
    let colors = band(text);
    for row in buffer[..WIDTH * BAND_HEIGHT].as_chunks_mut::<WIDTH>().0 {
        for (segment, color) in row.as_chunks_mut::<{ WIDTH / SEGMENTS }>().0.iter_mut().zip(colors) {
            segment.fill(color.to_xrgb());
        }
    }
    let title = if dirty { "notes.txt *" } else { "notes.txt" };
    glyphs::draw(buffer, 64, BAND_HEIGHT + 16, title);
    let mut y = BAND_HEIGHT + 16 + LINE_HEIGHT * 2;
    for line in text.split('\n') {
        if y + LINE_HEIGHT > HEIGHT {
            break;
        }
        glyphs::draw(buffer, 64, y, line);
        y += LINE_HEIGHT;
    }
}

pub fn rgba(text: &str, dirty: bool) -> Vec<u8> {
    let mut buffer = vec![0; WIDTH * HEIGHT];
    render(text, dirty, &mut buffer);
    buffer.into_iter().flat_map(|pixel| [(pixel >> 16) as u8, (pixel >> 8) as u8, pixel as u8, 255]).collect()
}

pub struct Notes {
    path: PathBuf,
    text: String,
    dirty: bool,
    ctrl: bool,
}

impl Notes {
    pub fn open(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).with_context(|| format!("cannot open notes {}", path.display()))?;
        ensure!(!text.chars().any(|ch| ch.is_control() && ch != '\n'), "notes must be plain text");
        Ok(Self { path: path.to_owned(), text, dirty: false, ctrl: false })
    }

    pub fn handle(&mut self, event: &Event) -> Result<bool> {
        let (key, text) = match event {
            Event::Modifiers(modifiers) => {
                self.ctrl = modifiers.ctrl;
                return Ok(false);
            }
            Event::Key { key, text, pressed: true, repeat: false, .. } => (key.as_str(), text.as_deref()),
            _ => return Ok(false),
        };
        match key {
            "s" | "S" if self.ctrl => {
                fs::write(&self.path, &self.text).with_context(|| format!("cannot save {}", self.path.display()))?;
                self.dirty = false;
            }
            _ if self.ctrl => return Ok(false),
            "Enter" => self.edit(|text| text.push('\n')),
            "Backspace" => self.edit(|text| {
                text.pop();
            }),
            _ => match text.filter(|text| !text.chars().any(char::is_control)) {
                Some(text) => self.edit(|buffer| buffer.push_str(text)),
                None => return Ok(false),
            },
        }
        Ok(true)
    }

    fn edit(&mut self, change: impl FnOnce(&mut String)) {
        change(&mut self.text);
        self.dirty = true;
    }

    pub fn draw(&self, buffer: &mut [u32]) {
        render(&self.text, self.dirty, buffer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Modifiers;

    fn key(key: &str, text: Option<&str>) -> Event {
        Event::Key { key: key.into(), code: String::new(), text: text.map(Into::into), pressed: true, repeat: false }
    }

    fn ctrl(on: bool) -> Event {
        Event::Modifiers(Modifiers { shift: false, ctrl: on, alt: false, super_key: false })
    }

    #[test]
    fn typing_edits_the_buffer_and_only_ctrl_s_saves_it() {
        let dir = tempfile_dir();
        let path = dir.join("notes.txt");
        fs::write(&path, "Plan").unwrap();
        let mut notes = Notes::open(&path).unwrap();
        for event in [key("Enter", Some("\r")), key("a", Some("a")), key("b", Some("b")), key("Backspace", None)] {
            assert!(notes.handle(&event).unwrap());
        }
        assert_eq!(notes.text, "Plan\na");
        assert!(notes.dirty);
        assert!(!notes.handle(&key("F1", None)).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), "Plan");
        notes.handle(&ctrl(true)).unwrap();
        assert!(!notes.handle(&key("x", Some("\u{18}"))).unwrap());
        assert!(notes.handle(&key("s", Some("\u{13}"))).unwrap());
        notes.handle(&ctrl(false)).unwrap();
        assert!(!notes.dirty);
        assert_eq!(fs::read_to_string(&path).unwrap(), "Plan\na");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_band_and_the_frame_follow_the_text() {
        assert_eq!(band("Plan"), band("Plan"));
        assert_ne!(rgba("Plan", false), rgba("Plan", true));
        assert_ne!(rgba("Plan\na", false), rgba("Plan\nb", false));
        assert_eq!(rgba("Plan", false).len(), WIDTH * HEIGHT * 4);
    }

    fn tempfile_dir() -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("opendyv-lab-notes-{}-{nanos}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        dir
    }
}
