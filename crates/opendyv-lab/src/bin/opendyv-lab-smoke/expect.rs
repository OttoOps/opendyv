use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use opendyv_lab::record::{Button, Event, Modifiers, Record, ScrollUnit};

use crate::supervisor::{Supervisor, pause};

pub const POINTER: (f64, f64) = (200.0, 150.0);
const SETTLE: Duration = Duration::from_millis(400);

pub struct LogTail {
    path: PathBuf,
    offset: u64,
    partial: Vec<u8>,
    lines: usize,
    pending: VecDeque<Record>,
}

impl LogTail {
    pub fn new(path: &Path) -> Self {
        Self { path: path.to_owned(), offset: 0, partial: Vec::new(), lines: 0, pending: VecDeque::new() }
    }

    fn read_new(&mut self) -> Result<()> {
        let mut file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).with_context(|| format!("cannot open {}", self.path.display())),
        };
        file.seek(SeekFrom::Start(self.offset))?;
        let mut fresh = Vec::new();
        self.offset += file.read_to_end(&mut fresh)? as u64;
        self.partial.extend(fresh);
        while let Some(end) = self.partial.iter().position(|&byte| byte == b'\n') {
            let line: Vec<u8> = self.partial.drain(..=end).collect();
            self.lines += 1;
            let text = std::str::from_utf8(&line[..end]).context("log line is not UTF-8")?;
            let record = Record::parse_line(text).with_context(|| {
                format!("line {} of {} is not a lab record: {text}", self.lines, self.path.display())
            })?;
            self.pending.push_back(record);
        }
        Ok(())
    }

    pub fn wait(
        &mut self,
        supervisor: &mut Supervisor,
        timeout: Duration,
        what: &str,
        mut matches: impl FnMut(&Event) -> bool,
    ) -> Result<Record> {
        supervisor.wait_for(timeout, what, |_, _| {
            self.read_new()?;
            while let Some(record) = self.pending.pop_front() {
                if matches(&record.event) {
                    return Ok(Some(record));
                }
            }
            Ok(None)
        })
    }

    pub fn pop_next(&mut self, supervisor: &mut Supervisor, timeout: Duration, what: &str) -> Result<Record> {
        supervisor.wait_for(timeout, what, |_, _| {
            self.read_new()?;
            Ok(self.pending.pop_front())
        })
    }

    pub fn drain(&mut self, supervisor: &mut Supervisor) -> Result<Vec<Record>> {
        supervisor.check_daemons()?;
        self.read_new()?;
        Ok(self.pending.drain(..).collect())
    }
}

pub trait Injector {
    fn name(&self) -> &'static str;
    fn pointer_to(&mut self, supervisor: &mut Supervisor, x: f64, y: f64) -> Result<()>;
    fn click_left(&mut self, supervisor: &mut Supervisor) -> Result<()>;
    fn wheel_up(&mut self, supervisor: &mut Supervisor) -> Result<()>;
    fn tap_a(&mut self, supervisor: &mut Supervisor) -> Result<()>;
    fn shift_tap_a(&mut self, supervisor: &mut Supervisor) -> Result<()>;
    fn left_button(&mut self, supervisor: &mut Supervisor, pressed: bool) -> Result<()>;
    fn escape(&mut self, supervisor: &mut Supervisor) -> Result<()>;
}

pub fn presented(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    timeout: Duration,
    size: (u32, u32),
) -> Result<Record> {
    let record =
        log.wait(supervisor, timeout, "the lab's presented record", |event| matches!(event, Event::Presented { .. }))?;
    let Event::Presented { width, height, scale } = record.event else { unreachable!() };
    ensure!((width, height) == size, "the lab presented {width}x{height}, expected {}x{}", size.0, size.1);
    ensure!(scale == 1.0, "the lab presented at scale {scale}, expected 1");
    Ok(record)
}

fn at_pointer(x: Option<f64>, y: Option<f64>) -> bool {
    (x, y) == (Some(POINTER.0), Some(POINTER.1))
}

fn shift(event: &Event, held: bool) -> bool {
    matches!(event, Event::Modifiers(Modifiers { shift, ctrl: false, alt: false, super_key: false }) if *shift == held)
}

fn key(event: &Event, name: &str, down: bool) -> bool {
    matches!(event, Event::Key { key, code, text, pressed, repeat: false }
        if key == name && code == "KeyA" && *pressed == down && (!down || text.as_deref() == Some(name)))
}

pub fn input_round(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    injector: &mut dyn Injector,
    timeout: Duration,
    say: &dyn Fn(&str),
) -> Result<()> {
    let via = injector.name();
    injector.pointer_to(supervisor, POINTER.0, POINTER.1)?;
    log.wait(
        supervisor,
        timeout,
        "the pointer at (200, 150)",
        |event| matches!(event, Event::Enter { x, y } | Event::Motion { x, y } if at_pointer(Some(*x), Some(*y))),
    )?;
    say(&format!("input ({via}): pointer moved to (200, 150)"));

    injector.click_left(supervisor)?;
    log.wait(
        supervisor,
        timeout,
        "a left press at (200, 150)",
        |event| matches!(event, Event::Button { button: Button::Left, pressed: true, x, y } if at_pointer(*x, *y)),
    )?;
    log.wait(
        supervisor,
        timeout,
        "a left release at (200, 150)",
        |event| matches!(event, Event::Button { button: Button::Left, pressed: false, x, y } if at_pointer(*x, *y)),
    )?;
    say(&format!("input ({via}): left click at (200, 150)"));

    log.drain(supervisor)?;
    injector.wheel_up(supervisor)?;
    check_wheel(supervisor, log, timeout)?;
    say(&format!("input ({via}): one wheel step up logged one scroll"));
    injector.tap_a(supervisor)?;
    log.wait(supervisor, timeout, "key a pressed", |event| key(event, "a", true))?;
    log.wait(supervisor, timeout, "key a released", |event| key(event, "a", false))?;
    say(&format!("input ({via}): key a pressed and released"));

    injector.shift_tap_a(supervisor)?;
    log.wait(supervisor, timeout, "shift held", |event| shift(event, true))?;
    log.wait(supervisor, timeout, "key A pressed with shift", |event| key(event, "A", true))?;
    chord_released(supervisor, log, timeout)?;
    say(&format!("input ({via}): shift+a gave A"));
    Ok(())
}

fn chord_released(supervisor: &mut Supervisor, log: &mut LogTail, timeout: Duration) -> Result<()> {
    let (mut shift_up, mut a_up) = (false, false);
    log.wait(supervisor, timeout, "KeyA and Shift released", |event| {
        shift_up |= shift(event, false);
        a_up |= matches!(event, Event::Key { code, pressed: false, repeat: false, .. } if code == "KeyA");
        shift_up && a_up
    })?;
    Ok(())
}

fn check_wheel(supervisor: &mut Supervisor, log: &mut LogTail, timeout: Duration) -> Result<()> {
    let first = log.wait(supervisor, timeout, "one wheel step up", |event| matches!(event, Event::Scroll { .. }))?;
    pause(SETTLE)?;
    let extra = log.drain(supervisor)?.iter().filter(|r| matches!(r.event, Event::Scroll { .. })).count();
    if extra > 0 {
        bail!("one wheel step logged {} scroll records", extra + 1);
    }
    ensure!(
        matches!(first.event, Event::Scroll { unit: ScrollUnit::Line, dx: 0.0, dy: 1.0, x, y }
        if at_pointer(x, y)),
        "unexpected wheel record: {:?}",
        first.event
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs::OpenOptions;
    use std::io::Write;

    use super::*;

    fn append(path: &Path, text: &str) {
        OpenOptions::new().create(true).append(true).open(path).unwrap().write_all(text.as_bytes()).unwrap();
    }

    fn setup() -> (crate::TestDir, Supervisor, LogTail) {
        let dir = crate::TestDir::new();
        let supervisor = Supervisor::new(&dir, BTreeMap::new()).unwrap();
        let log = LogTail::new(&dir.join("lab.jsonl"));
        (dir, supervisor, log)
    }

    #[test]
    fn the_chord_needs_both_releases_in_either_order() {
        let (dir, mut supervisor, mut log) = setup();
        let path = dir.join("lab.jsonl");
        let shift = r#"{"t_us":1,"kind":"modifiers","shift":false,"ctrl":false,"alt":false,"super":false}"#;
        let key = r#"{"t_us":1,"kind":"key","code":"KeyA","key":"a","pressed":false,"repeat":false,"text":null}"#;
        append(&path, &format!("{shift}\n"));
        let error = chord_released(&mut supervisor, &mut log, Duration::from_millis(30)).unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error:#}");
        for (first, second) in [(key, shift), (shift, key)] {
            append(&path, &format!("{first}\n{second}\n"));
            chord_released(&mut supervisor, &mut log, Duration::from_secs(1)).unwrap();
        }
    }

    #[test]
    fn a_wrong_scroll_before_the_expected_one_fails() {
        let (dir, mut supervisor, mut log) = setup();
        for dy in [-1, 1] {
            append(
                &dir.join("lab.jsonl"),
                &format!(
                    r#"{{"t_us":1,"kind":"scroll","x":200,"y":150,"dx":0,"dy":{dy},"unit":"line"}}
"#
                ),
            );
        }
        let error = check_wheel(&mut supervisor, &mut log, Duration::from_secs(1)).unwrap_err();
        assert!(error.to_string().contains("2 scroll records"), "{error:#}");
    }

    #[test]
    fn records_split_across_writes_are_read_whole() {
        let (dir, mut supervisor, mut log) = setup();
        let path = dir.join("lab.jsonl");
        assert!(log.drain(&mut supervisor).unwrap().is_empty());
        append(&path, r#"{"t_us":1,"kind":"motion","x":1.0,"#);
        assert!(log.drain(&mut supervisor).unwrap().is_empty());
        append(&path, "\"y\":2.0}\n{\"t_us\":2,\"kind\":\"presented\",\"width\":1280,\"height\":720,\"scale\":1.0}\n");
        let record = presented(&mut supervisor, &mut log, Duration::from_secs(1), (1280, 720)).unwrap();
        assert_eq!(record.t_us, 2);
    }

    #[test]
    fn a_line_that_is_not_a_record_fails_the_wait() {
        let (dir, mut supervisor, mut log) = setup();
        append(&dir.join("lab.jsonl"), "{\"kind\":\"motion\"}\n");
        let error = log.wait(&mut supervisor, Duration::from_secs(1), "anything", |_| true).unwrap_err();
        assert!(format!("{error:#}").contains("line 1"), "{error:#}");
    }

    #[test]
    fn a_presented_record_at_the_wrong_size_or_scale_fails() {
        let (dir, mut supervisor, mut log) = setup();
        append(
            &dir.join("lab.jsonl"),
            "{\"t_us\":2,\"kind\":\"presented\",\"width\":1920,\"height\":1080,\"scale\":1.0}\n",
        );
        let error = presented(&mut supervisor, &mut log, Duration::from_secs(1), (1280, 720)).unwrap_err();
        assert!(error.to_string().contains("1920x1080"));
        append(
            &dir.join("lab.jsonl"),
            "{\"t_us\":3,\"kind\":\"presented\",\"width\":1280,\"height\":720,\"scale\":2.0}\n",
        );
        let error = presented(&mut supervisor, &mut log, Duration::from_secs(1), (1280, 720)).unwrap_err();
        assert!(error.to_string().contains("scale 2"));
    }

    #[test]
    fn a_missing_record_times_out_with_what_was_awaited() {
        let (_dir, mut supervisor, mut log) = setup();
        let error = log.wait(&mut supervisor, Duration::from_millis(50), "key a pressed", |_| true).unwrap_err();
        assert!(error.to_string().contains("waiting for key a pressed"));
    }

    #[test]
    fn key_and_modifier_matchers_check_every_field() {
        let event = |key: &str, text: Option<&str>, pressed| Event::Key {
            key: key.into(),
            code: "KeyA".into(),
            text: text.map(Into::into),
            pressed,
            repeat: false,
        };
        assert!(key(&event("a", Some("a"), true), "a", true));
        assert!(key(&event("a", None, false), "a", false));
        assert!(!key(&event("a", Some("b"), true), "a", true));
        assert!(!key(&event("A", Some("A"), true), "a", true));
        assert!(shift(&Event::Modifiers(Modifiers { shift: true, ctrl: false, alt: false, super_key: false }), true));
        assert!(!shift(&Event::Modifiers(Modifiers { shift: true, ctrl: true, alt: false, super_key: false }), true));
    }
}
