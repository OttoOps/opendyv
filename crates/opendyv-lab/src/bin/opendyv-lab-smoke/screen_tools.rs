//! The on-screen mask tools against a real desktop: a probe process opens the selector and the
//! zone border over the lab window while it streams the display, and the session drives the
//! selector with real input and checks the local screen. The stream must never show the
//! selector or the border, while the local screen must.

use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use opendyv_lab::fiducial::{Pattern, Rgb};
use opendyv_platform::{
    DisplayInfo, H264ScreenCapturer, NormalizedRect, PolicyEdit, PolicyOrigin, PrivacyMaskProvider, PrivacyPolicy,
    PrivacyPolicyHandle, PrivacyProfile, RegionKind, RegionMask, RuleScope, ScreenGuards, ScreenSelector, Selection,
    ZoneBorder,
};
use openh264::decoder::Decoder;
use serde::{Deserialize, Serialize};

use crate::capture::{Frame, color_delta};
use crate::e2e::{ScreenCapture, blend};
use crate::expect::Injector;
use crate::supervisor::{Supervisor, deadline};
use crate::{Context, HEIGHT, WIDTH};

/// The zone the session drags, in screen pixels. Its edges cross the middle of fiducial cells, so
/// a border line drawn along them lands on flat color.
const ZONE: Area = Area { x0: 360, y0: 180, x1: 920, y1: 468 };
const SCREEN: Area = Area { x0: 0, y0: 0, x1: WIDTH, y1: HEIGHT };
const TINT: Rgb = Rgb::new(0x0A, 0x0D, 0x13);
const TINT_ALPHA: f64 = 64.0 / 255.0;
const INK: Rgb = Rgb::new(0xEB, 0x57, 0x57);
const INK_ALPHA: f64 = 176.0 / 255.0;
const ZONE_ID: &str = "lab-screen-zone";
const PHASES: &str = "phases";
const SUMMARY: &str = "summary.json";
const BORDER_SEEN: &str = "border-seen";
const BORDER_GONE: &str = "border-gone";
const STEP: Duration = Duration::from_millis(60);
const PROBE_LIMIT: Duration = Duration::from_secs(60);
const EDGE: u32 = 8;
const WATCHED: usize = 12;
const PIXEL_TOLERANCE: u8 = 48;
const DARK: u8 = 48;

#[derive(Clone, Copy)]
struct Area {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
}

impl Area {
    fn contains(self, x: u32, y: u32) -> bool {
        (self.x0..self.x1).contains(&x) && (self.y0..self.y1).contains(&y)
    }

    fn near_edge(self, x: u32, y: u32) -> bool {
        let across = |v: u32, lo: u32, hi: u32| v + EDGE >= lo && v < hi + EDGE;
        let on_x = across(x, self.x0, self.x1) && (x.abs_diff(self.x0) < EDGE || x.abs_diff(self.x1) < EDGE);
        let on_y = across(y, self.y0, self.y1) && (y.abs_diff(self.y0) < EDGE || y.abs_diff(self.y1) < EDGE);
        (on_x && across(y, self.y0, self.y1)) || (on_y && across(x, self.x0, self.x1))
    }

    fn inset(self, by: u32) -> Self {
        Self { x0: self.x0 + by, y0: self.y0 + by, x1: self.x1 - by, y1: self.y1 - by }
    }

    fn normalized(self) -> NormalizedRect {
        let (w, h) = (f64::from(WIDTH), f64::from(HEIGHT));
        NormalizedRect::new(
            f64::from(self.x0) / w,
            f64::from(self.y0) / h,
            f64::from(self.x1 - self.x0) / w,
            f64::from(self.y1 - self.y0) / h,
        )
        .expect("the lab zone lies on the screen")
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Summary {
    backend: String,
    selecting_frames: [usize; 2],
    drawn: [f64; 4],
    zone_frames: usize,
    outlined_frames: usize,
    removal_frames: usize,
}

pub fn verify(
    supervisor: &mut Supervisor,
    context: &Context,
    input: &mut dyn Injector,
    screen: ScreenCapture,
) -> Result<()> {
    let dir = supervisor.dir().join("screen-tools");
    fs::create_dir_all(&dir)?;
    let exe = std::env::current_exe().context("cannot locate opendyv-lab-smoke for the screen tools probe")?;
    let pid = supervisor.start(
        "probe-screen-tools",
        exe,
        [OsStr::new("probe-screen-tools"), OsStr::new("--fixture-out"), dir.as_os_str()],
    )?;
    let shot = dir.join("screen");
    let look = |supervisor: &mut Supervisor, what: &str, test: fn(&Frame) -> bool| -> Result<()> {
        supervisor
            .wait_for(context.timeout, what, |supervisor, until| {
                supervisor.check_daemons()?;
                Ok(test(&screen(supervisor, until, &shot)?).then_some(()))
            })
            .with_context(|| format!("last local screen saved at {}", shot.display()))
    };

    wait_phase(supervisor, context, &dir, "selecting-esc")?;
    look(supervisor, "the selector's tint on the local screen", tinted)?;
    input.escape(supervisor)?;
    wait_phase(supervisor, context, &dir, "selecting-drag")?;
    look(supervisor, "the selector's tint on the local screen again", tinted)?;
    input.pointer_to(supervisor, f64::from(ZONE.x0), f64::from(ZONE.y0))?;
    input.left_button(supervisor, true)?;
    input.pointer_to(supervisor, f64::from(ZONE.x0 + ZONE.x1) / 2.0, f64::from(ZONE.y0 + ZONE.y1) / 2.0)?;
    input.pointer_to(supervisor, f64::from(ZONE.x1), f64::from(ZONE.y1))?;
    input.left_button(supervisor, false)?;
    wait_phase(supervisor, context, &dir, "outlining")?;
    look(supervisor, "the zone's border on the local screen", outlined)?;
    fs::write(dir.join(BORDER_SEEN), "")?;
    wait_phase(supervisor, context, &dir, "zone-removed")?;
    look(supervisor, "the border to leave the local screen", |frame| !outlined(frame) && !tinted(frame))?;
    fs::write(dir.join(BORDER_GONE), "")?;

    let child = supervisor.expect_daemon_exit(pid)?;
    supervisor.finish_expected_daemon(child, deadline(context.timeout)?)?;
    let summary: Summary =
        serde_json::from_slice(&fs::read(dir.join(SUMMARY))?).context("cannot parse the screen tools summary")?;
    (context.say)(&format!(
        "screen tools ({}): Esc closed the selector after {} stream frames, all masked; a drag drew zone \
         {:.4},{:.4} {:.4}x{:.4} over {} more masked frames",
        summary.backend,
        summary.selecting_frames[0],
        summary.drawn[0],
        summary.drawn[1],
        summary.drawn[2],
        summary.drawn[3],
        summary.selecting_frames[1],
    ));
    (context.say)(&format!(
        "screen tools: the zone masked {} frames behind an IDR; the border showed on the local screen and in none \
         of {} stream frames, nor in {} frames after the zone was removed under it",
        summary.zone_frames, summary.outlined_frames, summary.removal_frames,
    ));
    Ok(())
}

fn wait_phase(supervisor: &mut Supervisor, context: &Context, dir: &Path, phase: &str) -> Result<()> {
    let path = dir.join(PHASES);
    supervisor.wait_for(context.timeout, &format!("the screen tools probe to reach {phase}"), |supervisor, _| {
        supervisor.check_daemons()?;
        let phases = fs::read_to_string(&path).unwrap_or_default();
        Ok(phases.lines().any(|line| line == phase).then_some(()))
    })
}

fn cell_interior(pattern: &Pattern, x: u32, y: u32) -> bool {
    pattern
        .cell_at(x, y)
        .and_then(|cell| pattern.cell_bounds(cell))
        .is_some_and(|b| x >= b.left + 4 && x + 4 < b.right && y >= b.top + 4 && y + 4 < b.bottom)
}

fn tinted(frame: &Frame) -> bool {
    let pattern = Pattern::new(frame.width, frame.height).expect("the lab size is larger than the grid");
    let (mut cells, mut tinted) = (0, 0);
    for row in 0..opendyv_lab::fiducial::ROWS {
        for column in 0..opendyv_lab::fiducial::COLUMNS {
            let (x, y) = pattern.cell_bounds(opendyv_lab::fiducial::Cell { column, row }).unwrap().center();
            let expected = pattern.color_at(x, y).unwrap();
            cells += 1;
            tinted += usize::from(color_delta(frame.pixel(x, y), blend(expected, TINT, TINT_ALPHA)) <= 12);
        }
    }
    tinted * 5 >= cells * 4
}

fn inked(pattern: &Pattern, x: u32, y: u32, pixel: Rgb) -> bool {
    let under = pattern.color_at(x, y).expect("inside the lab screen");
    color_delta(pixel, blend(under, INK, INK_ALPHA)) <= 24 && color_delta(pixel, under) > PIXEL_TOLERANCE
}

fn outlined(frame: &Frame) -> bool {
    let pattern = Pattern::new(frame.width, frame.height).expect("the lab size is larger than the grid");
    let (mx, my) = ((ZONE.x0 + ZONE.x1) / 2, (ZONE.y0 + ZONE.y1) / 2);
    let ink = |x: u32, y: u32| inked(&pattern, x, y, frame.pixel(x, y));
    (0..6).any(|d| ink(mx, ZONE.y0 + d))
        && (0..6).any(|d| ink(mx, ZONE.y1 - 1 - d))
        && (0..6).any(|d| ink(ZONE.x0 + d, my))
        && (0..6).any(|d| ink(ZONE.x1 - 1 - d, my))
}

pub fn run_probe(dir: Option<&Path>) -> ExitCode {
    match dir.context("probe-screen-tools needs --fixture-out").and_then(probe) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("screen tools probe failed: {error:#}");
            ExitCode::FAILURE
        }
    }
}

struct Stream {
    capturer: H264ScreenCapturer,
    decoder: Decoder,
    provider: Arc<PrivacyMaskProvider>,
    pattern: Pattern,
    frames: usize,
}

impl Stream {
    fn next(&mut self) -> Result<(bool, Frame)> {
        std::thread::sleep(STEP);
        let encoded = self.capturer.capture_and_encode().context("capture failed")?;
        self.provider.health().record_keyframe_written(encoded.protect_epoch);
        let picture = self.decoder.decode(&encoded.annex_b)?.context("the decoder returned no picture")?;
        self.frames += 1;
        Ok((encoded.is_keyframe, Frame::from_yuv(&picture)))
    }

    fn until(&mut self, what: &str, test: impl Fn(&Self, &Frame) -> bool) -> Result<()> {
        let until = Instant::now() + PROBE_LIMIT;
        loop {
            let (_, frame) = self.next()?;
            if test(self, &frame) {
                return Ok(());
            }
            ensure!(Instant::now() < until, "timed out waiting for {what} (frame {})", self.frames);
        }
    }

    /// Checks every frame with `check` until the session writes `signal` and at least `WATCHED`
    /// frames have passed, and counts them.
    fn watch(&mut self, signal: &Path, check: impl Fn(&Self, &Frame) -> Result<()>) -> Result<usize> {
        let until = Instant::now() + PROBE_LIMIT;
        let mut frames = 0;
        while frames < WATCHED || !signal.exists() {
            ensure!(Instant::now() < until, "timed out waiting for {}", signal.display());
            let (_, frame) = self.next()?;
            check(self, &frame).with_context(|| format!("stream frame {}", self.frames))?;
            frames += 1;
        }
        Ok(frames)
    }

    fn samples(&self, frame: &Frame, area: Area) -> impl Iterator<Item = (u32, u32, Rgb)> {
        (area.y0..area.y1).step_by(4).flat_map(move |y| {
            (area.x0..area.x1)
                .step_by(4)
                .filter(move |&x| cell_interior(&self.pattern, x, y))
                .map(move |x| (x, y, frame.pixel(x, y)))
        })
    }

    fn dark_share(&self, frame: &Frame, area: Area) -> f64 {
        let (mut all, mut dark) = (0usize, 0usize);
        for (_, _, pixel) in self.samples(frame, area) {
            all += 1;
            dark += usize::from(pixel.r.max(pixel.g).max(pixel.b) < DARK);
        }
        dark as f64 / all.max(1) as f64
    }

    /// Samples that differ from the lab window, away from the edges of `masked`.
    fn stray(&self, frame: &Frame, masked: Option<Area>) -> usize {
        self.samples(frame, SCREEN)
            .filter(|&(x, y, _)| masked.is_none_or(|zone| !zone.contains(x, y) && !zone.near_edge(x, y)))
            .filter(|&(x, y, pixel)| color_delta(pixel, self.pattern.color_at(x, y).unwrap()) > PIXEL_TOLERANCE)
            .count()
    }

    /// Pixels of border ink around the zone's edges.
    fn ink(&self, frame: &Frame) -> usize {
        let band =
            Area { x0: ZONE.x0 - 2 * EDGE, y0: ZONE.y0 - 2 * EDGE, x1: ZONE.x1 + 2 * EDGE, y1: ZONE.y1 + 2 * EDGE };
        (band.y0..band.y1)
            .flat_map(|y| (band.x0..band.x1).map(move |x| (x, y)))
            .filter(|&(x, y)| ZONE.near_edge(x, y) && cell_interior(&self.pattern, x, y))
            .filter(|&(x, y)| inked(&self.pattern, x, y, frame.pixel(x, y)))
            .count()
    }
}

fn phase(dir: &Path, name: &str) -> Result<()> {
    use std::io::Write as _;
    let mut file = fs::OpenOptions::new().create(true).append(true).open(dir.join(PHASES))?;
    writeln!(file, "{name}")?;
    Ok(())
}

fn select(stream: &mut Stream, display: &DisplayInfo, handle: &PrivacyPolicyHandle) -> Result<(Selection, usize)> {
    let mut selector = ScreenSelector::start(display, handle, RegionKind::Exclude, || {})
        .map_err(|reason| anyhow::anyhow!("the selector did not open: {reason}"))?;
    let until = Instant::now() + PROBE_LIMIT;
    let mut frames = 0;
    loop {
        if let Some(selection) = selector.poll() {
            ensure!(frames > 0, "the selection ended before a frame was streamed");
            return Ok((selection, frames));
        }
        ensure!(Instant::now() < until, "the selection never ended");
        let (keyframe, frame) = stream.next()?;
        ensure!(frames > 0 || keyframe, "the first frame under the selector was not an IDR");
        let dark = stream.dark_share(&frame, SCREEN);
        ensure!(dark > 0.97, "stream frame {} showed the desktop under the selector ({dark:.3} dark)", stream.frames);
        frames += 1;
    }
}

/// A policy whose screen guards reach the other registries on the desktop only through their
/// shared directory, as a separate session's would.
fn desktop_policy() -> Result<PrivacyPolicyHandle> {
    let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, PrivacyPolicy::default())?;
    handle.share_guards(&ScreenGuards::on_desktop());
    Ok(handle)
}

fn both(handles: [&PrivacyPolicyHandle; 2], edit: &PolicyEdit) -> Result<()> {
    for handle in handles {
        handle.update(edit.clone(), PolicyOrigin::Session)?;
    }
    Ok(())
}

fn probe(dir: &Path) -> Result<()> {
    let handle = desktop_policy()?;
    let tools = desktop_policy()?;
    let provider = Arc::new(PrivacyMaskProvider::new(handle.clone()));
    let mut capturer = H264ScreenCapturer::open_primary(WIDTH, 10)?;
    capturer.set_privacy(Arc::clone(&provider));
    ensure!(capturer.dimensions() == (WIDTH, HEIGHT), "unexpected stream size {:?}", capturer.dimensions());
    let display = capturer.display().clone();
    let backend = capturer.backend_name().to_owned();
    let pattern = Pattern::new(WIDTH, HEIGHT).expect("the lab size is larger than the grid");
    let mut stream = Stream { capturer, decoder: Decoder::new()?, provider, pattern, frames: 0 };
    stream.until("the lab window in the stream", |stream, frame| stream.stray(frame, None) == 0)?;

    phase(dir, "selecting-esc")?;
    let (cancelled, esc_frames) = select(&mut stream, &display, &tools)?;
    ensure!(matches!(cancelled, Selection::Cancelled), "Esc ended the selection with {cancelled:?}");
    stream.until("the lab window after Esc", |stream, frame| stream.stray(frame, None) == 0)?;
    ensure!(handle.load().policy().regions.is_empty(), "a cancelled selection changed the policy");

    phase(dir, "selecting-drag")?;
    let (drawn, drag_frames) = select(&mut stream, &display, &tools)?;
    let Selection::Drawn(rect) = drawn else { bail!("the drag ended the selection with {drawn:?}") };
    let expected = ZONE.normalized();
    let off = [
        rect.x() - expected.x(),
        rect.y() - expected.y(),
        rect.width() - expected.width(),
        rect.height() - expected.height(),
    ];
    ensure!(off.iter().all(|d| d.abs() < 2.0 / f64::from(WIDTH)), "the drag drew {rect:?}, expected {expected:?}");
    stream.until("the lab window after the drag", |stream, frame| stream.stray(frame, None) == 0)?;
    ensure!(handle.load().policy().regions.is_empty(), "the selector changed the policy itself");

    let zone = RegionMask {
        id: ZONE_ID.into(),
        label: "Lab zone".into(),
        kind: RegionKind::Exclude,
        display: Some(display.name.clone()),
        rect,
        enabled: true,
        scope: RuleScope::Session,
    };
    both([&handle, &tools], &PolicyEdit::AddRegion(zone))?;
    let (keyframe, frame) = stream.next()?;
    ensure!(keyframe, "the first frame after the new zone was not an IDR");
    let hidden = stream.dark_share(&frame, ZONE.inset(EDGE));
    let stray = stream.stray(&frame, Some(ZONE));
    ensure!(hidden > 0.97 && stray == 0, "the new zone did not mask: {hidden:.3} dark, {stray} stray outside");
    let mut zone_frames = 1;
    for _ in 0..4 {
        let (_, frame) = stream.next()?;
        ensure!(stream.dark_share(&frame, ZONE.inset(EDGE)) > 0.97, "the zone stopped masking");
        zone_frames += 1;
    }

    let border = ZoneBorder::start(&display, &tools, |_| {})
        .map_err(|reason| anyhow::anyhow!("the zone border did not open: {reason}"))?;
    phase(dir, "outlining")?;
    let outlined_frames = stream.watch(&dir.join(BORDER_SEEN), |stream, frame| {
        let ink = stream.ink(frame);
        let stray = stream.stray(frame, Some(ZONE));
        let hidden = stream.dark_share(frame, ZONE.inset(EDGE));
        ensure!(ink == 0 && stray == 0 && hidden > 0.97, "{ink} ink, {stray} stray, {hidden:.3} of the zone dark");
        Ok(())
    })?;
    both([&handle, &tools], &PolicyEdit::RemoveRegion(ZONE_ID.into()))?;
    phase(dir, "zone-removed")?;
    let removal_frames = stream.watch(&dir.join(BORDER_GONE), |stream, frame| {
        let ink = stream.ink(frame);
        let stray = stream.stray(frame, Some(ZONE));
        ensure!(ink == 0 && stray == 0, "{ink} ink and {stray} stray pixels after the zone was removed");
        Ok(())
    })?;
    stream.until("the lab window after the border", |stream, frame| stream.stray(frame, None) == 0)?;
    drop(border);

    let summary = Summary {
        backend,
        selecting_frames: [esc_frames, drag_frames],
        drawn: [rect.x(), rect.y(), rect.width(), rect.height()],
        zone_frames,
        outlined_frames,
        removal_frames,
    };
    fs::write(dir.join(SUMMARY), serde_json::to_vec(&summary)?)?;
    phase(dir, "done")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edges_are_near_from_both_sides_and_only_along_the_zone() {
        assert!(ZONE.near_edge(ZONE.x0, 300) && ZONE.near_edge(ZONE.x0 - 7, 300) && ZONE.near_edge(ZONE.x0 + 7, 300));
        assert!(!ZONE.near_edge(ZONE.x0 + 8, 300) && !ZONE.near_edge(ZONE.x0 - 8, 300));
        assert!(ZONE.near_edge(640, ZONE.y1 - 1) && !ZONE.near_edge(640, ZONE.y1 + 8));
        assert!(!ZONE.near_edge(ZONE.x0, ZONE.y0 - 20), "beyond the corner");
        assert!(!ZONE.near_edge(640, 300), "the middle of the zone");
    }

    #[test]
    fn the_zone_maps_to_the_rect_its_drag_draws() {
        let rect = ZONE.normalized();
        let drawn = opendyv_platform::screen_selection(
            (f64::from(ZONE.x0), f64::from(ZONE.y0)),
            (f64::from(ZONE.x1), f64::from(ZONE.y1)),
            (f64::from(WIDTH), f64::from(HEIGHT)),
            1.0,
        )
        .unwrap();
        assert_eq!(drawn, rect);
    }

    #[test]
    fn the_local_checks_tell_the_tint_and_the_border_from_the_lab_window() {
        let pattern = Pattern::new(WIDTH, HEIGHT).unwrap();
        let plain = |paint: &dyn Fn(u32, u32, Rgb) -> Rgb| {
            let pixels = (0..HEIGHT)
                .flat_map(|y| (0..WIDTH).map(move |x| (x, y)))
                .map(|(x, y)| paint(x, y, pattern.color_at(x, y).unwrap()))
                .collect();
            Frame::new(WIDTH, HEIGHT, pixels).unwrap()
        };
        let lab = plain(&|_, _, color| color);
        assert!(!tinted(&lab) && !outlined(&lab));
        assert!(tinted(&plain(&|_, _, color| blend(color, TINT, TINT_ALPHA))));
        let border = plain(&|x, y, color| {
            let line = ZONE.contains(x, y) && !ZONE.inset(3).contains(x, y) && ZONE.inset(1).contains(x, y);
            if line { blend(color, INK, INK_ALPHA) } else { color }
        });
        assert!(outlined(&border) && !tinted(&border));
    }
}
