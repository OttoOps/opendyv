#![cfg(windows)]

use std::io::Write;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opendyv_lab::fiducial::{Frame, Rgb};
use opendyv_lab::mock::{MockConfig, MockPeer, MockServer, PeerAction, PeerObservation};
use opendyv_protocol::{CloseReason, CommandUpdate};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

#[path = "support/win32.rs"]
mod win32;

use win32::{App, Area, Overlay, click, plain_screenshot, press, screen_size, screenshot};

/// Prints a result past the test harness, which hides what passing tests print.
macro_rules! report {
    ($($part:tt)*) => {
        let _ = writeln!(std::io::stderr(), $($part)*);
    };
}

const WAIT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(40);
/// How long a state has to hold before it counts as steady.
const HOLD: Duration = Duration::from_millis(1200);
const TOLERANCE: u8 = 32;
const PAPER: Rgb = Rgb::new(96, 96, 96);
const INK: Rgb = Rgb::new(255, 0, 255);
const VEIL_ALPHA: f64 = 128.0 / 255.0;
const KEY_A: u16 = 0x41;

/// The tests share one screen, one keyboard focus and one overlay window class.
static DESKTOP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

type Decoded = Arc<Mutex<Option<Vec<(usize, Frame)>>>>;

struct Session {
    peer: MockPeer,
    server: MockServer,
    child: Child,
    log: Arc<Mutex<String>>,
    batch: u64,
    /// Every frame decoded since a check of the video last looked, with its index, while one runs.
    decoded: Decoded,
    _config: tempfile::TempDir,
}

impl Session {
    async fn start(args: &[&str]) -> Self {
        let decoded = Decoded::default();
        let sink = Arc::clone(&decoded);
        let peer = MockPeer::inspecting_frames(Arc::new(move |frame| {
            if let Some(frames) = &mut *sink.lock().unwrap() {
                frames.push((frame.index, frame.rgb.clone()));
            }
            Ok(())
        }));
        let config = MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() };
        let server = MockServer::start(config).await.unwrap();
        let config = tempfile::tempdir().unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_opendyv"))
            .args(["run", "--dry-run", "--no-audio", "--no-ice-servers", "--max-width", "640"])
            .args(["--signaling-url", &server.signaling_url()])
            .args(args)
            .env("OPENDYV_ACCESS_TOKEN", "synthetic-windows-test")
            .env("OPENDYV_ACCOUNT_ID", "synthetic")
            .env("OPENDYV_CONFIG_DIR", config.path())
            .env("OPENDYV_NO_UPDATE_CHECK", "1")
            .env("RUST_LOG", "info")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let log = Arc::new(Mutex::new(String::new()));
        let (mut lines, sink) = (BufReader::new(child.stderr.take().unwrap()).lines(), Arc::clone(&log));
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                eprintln!("opendyv: {line}");
                let mut log = sink.lock().unwrap();
                log.push_str(&line);
                log.push('\n');
            }
        });
        let session = Self { peer, server, child, log, batch: 0, decoded, _config: config };
        session
            .wait_for("two decoded frames", |o| o.channel_opened && o.video.first().is_some_and(|v| v.frames >= 2))
            .await;
        session
    }

    async fn wait_for(&self, what: &str, condition: impl FnMut(&PeerObservation) -> bool) -> PeerObservation {
        match self.peer.wait_until(WAIT, condition).await {
            Ok(seen) => seen,
            Err(err) => panic!("{what}: {err}"),
        }
    }

    fn process(&self) -> u32 {
        self.child.id().unwrap()
    }

    fn picture(&self) -> (f64, f64) {
        let (width, height) = self.peer.observation().video[0].dimensions.unwrap();
        (width as f64, height as f64)
    }

    async fn command(&mut self, commands: &[Value]) {
        self.batch += 1;
        let batch = self.batch;
        let ids: Vec<_> = (0..commands.len()).map(|at| format!("batch{batch}-{at}")).collect();
        let updates: Vec<CommandUpdate> = ids
            .iter()
            .zip(commands)
            .map(|(id, command)| serde_json::from_value(json!({"op": "ready", "id": id, "command": command})).unwrap())
            .collect();
        self.peer.act(vec![PeerAction::commands(batch, updates)]).await.unwrap();
        self.wait_for("command results", |o| {
            let results: Vec<Value> = o
                .command_result_messages
                .iter()
                .map(|message| serde_json::from_slice::<Value>(message).unwrap())
                .flat_map(|event| event["results"].as_array().cloned().unwrap_or_default())
                .collect();
            ids.iter()
                .all(|id| results.iter().any(|result| result["command_id"] == **id && result["status"] == "succeeded"))
        })
        .await;
    }

    async fn draw(&mut self) -> Drawing {
        let drawing = Drawing { picture: self.picture() };
        self.command(&drawing.commands()).await;
        drawing
    }

    async fn clear(&mut self) {
        self.command(&[json!({"type": "annotations.clear"})]).await;
    }

    /// Waits until a decoded frame passes `check`, then requires every later frame to pass it too.
    async fn video(&self, what: &str, check: impl Fn(&View) -> Result<(), String>) {
        *self.decoded.lock().unwrap() = Some(Vec::new());
        let (deadline, mut last) = (Instant::now() + WAIT, String::from("no frame"));
        let mut held: Option<(Instant, usize)> = None;
        while held.is_none_or(|(since, frames)| since.elapsed() < HOLD || frames < 6) {
            assert!(Instant::now() < deadline, "the video did not hold {what}, {held:?}: {last}");
            sleep(POLL).await;
            let decoded = self.decoded.lock().unwrap().replace(Vec::new()).unwrap();
            for (index, frame) in decoded {
                let result = check(&View::whole(&frame, frame_size(&frame)));
                match (&mut held, result) {
                    (Some((_, frames)), Ok(())) => *frames += 1,
                    (Some(_), Err(err)) => panic!("frame {index} of the video stopped showing {what}: {err}"),
                    (None, Ok(())) => held = Some((Instant::now(), 1)),
                    (None, Err(err)) => last = err,
                }
            }
        }
        *self.decoded.lock().unwrap() = None;
        report!("video: {what} in {} consecutive decoded frames", held.unwrap().1);
    }

    fn logged(&self, line: &str) -> bool {
        self.log.lock().unwrap().contains(line)
    }

    async fn wait_logged(&self, line: &str) {
        until(&format!("the log line {line:?}"), || self.logged(line).then_some(()).ok_or_else(String::new)).await;
    }

    async fn finish(mut self) {
        let video = self.peer.observation().video;
        assert_eq!(video.len(), 1);
        assert_eq!(video[0].error_count, 0, "{:?}", video[0].errors);
        self.peer.act(vec![PeerAction::session_closed(CloseReason::ServerClosed, "done")]).await.unwrap();
        assert!(timeout(WAIT, self.child.wait()).await.unwrap().unwrap().success());
        self.wait_for("the closed session", |o| o.channel_closed && o.video[0].closed).await;
        self.peer.shutdown().await;
        self.server.shutdown().await;
        assert_eq!(Overlay::find(), None, "the overlay window outlived its session");
    }
}

/// Where a picture shows in a frame: the whole decoded frame, or a rectangle of the screen.
struct View<'a> {
    frame: &'a Frame,
    origin: (f64, f64),
    scale: (f64, f64),
}

fn frame_size(frame: &Frame) -> (f64, f64) {
    (f64::from(frame.width), f64::from(frame.height))
}

impl<'a> View<'a> {
    fn whole(frame: &'a Frame, picture: (f64, f64)) -> Self {
        Self::within(frame, picture, (0, 0, frame.width as i32, frame.height as i32))
    }

    fn within(frame: &'a Frame, (width, height): (f64, f64), area: Area) -> Self {
        Self {
            frame,
            origin: (f64::from(area.0), f64::from(area.1)),
            scale: (f64::from(area.2) / width, f64::from(area.3) / height),
        }
    }

    fn screen_point(&self, (x, y): (f64, f64)) -> (i32, i32) {
        ((self.origin.0 + x * self.scale.0) as i32, (self.origin.1 + y * self.scale.1) as i32)
    }

    fn pixel(&self, at: (f64, f64)) -> Rgb {
        let (x, y) = self.screen_point(at);
        self.frame.pixel(x as u32, y as u32)
    }

    fn expect(&self, what: &str, at: (f64, f64), expected: Rgb) -> Result<(), String> {
        let found = self.pixel(at);
        if delta(found, expected) <= TOLERANCE {
            Ok(())
        } else {
            Err(format!("{what} at {at:?}, pixel {:?}: {found:?}, not {expected:?}", self.screen_point(at)))
        }
    }
}

fn delta(a: Rgb, b: Rgb) -> u8 {
    a.r.abs_diff(b.r).max(a.g.abs_diff(b.g)).max(a.b.abs_diff(b.b))
}

fn blend(base: Rgb, paint: Rgb, alpha: f64) -> Rgb {
    let mix = |b: u8, p: u8| (f64::from(b) * (1.0 - alpha) + f64::from(p) * alpha).round() as u8;
    Rgb::new(mix(base.r, paint.r), mix(base.g, paint.g), mix(base.b, paint.b))
}

/// A pen stroke, a half-transparent veil and a callout, placed in pixels of a `picture`.
#[derive(Clone, Copy)]
struct Drawing {
    picture: (f64, f64),
}

impl Drawing {
    fn at(&self, x: f64, y: f64) -> (f64, f64) {
        ((self.picture.0 * x).round(), (self.picture.1 * y).round())
    }

    fn stroke(&self) -> [(f64, f64); 2] {
        [self.at(0.25, 0.35), self.at(0.45, 0.35)]
    }

    fn veil(&self) -> [(f64, f64); 2] {
        [self.at(0.25, 0.5), self.at(0.45, 0.65)]
    }

    fn callout(&self) -> (f64, f64) {
        self.at(0.52, 0.35)
    }

    fn commands(&self) -> [Value; 3] {
        let point = |(x, y): (f64, f64)| json!({"x": x, "y": y});
        let ([from, to], [corner, end]) = (self.stroke(), self.veil());
        [
            json!({"type": "ink", "ink": {"tool": "pen", "gesture": "stroke", "points": [point(from), point(to)],
                "color": "#ff00ff", "size": 12}}),
            json!({"type": "fill", "x": corner.0, "y": corner.1, "size": [end.0 - corner.0, end.1 - corner.1],
                "style": {"color": "#00ff0080"}}),
            json!({"type": "ink", "ink": {"tool": "text1", "gesture": "stroke", "points": [point(self.callout())],
                "text": "Click here"}}),
        ]
    }

    fn stroke_points(&self) -> impl Iterator<Item = (f64, f64)> {
        let [from, to] = self.stroke();
        (0..=8).map(move |step| (from.0 + (to.0 - from.0) * f64::from(step) / 8.0, from.1))
    }

    fn veil_points(&self) -> impl Iterator<Item = (f64, f64)> {
        let [from, to] = self.veil();
        [(0.1, 0.15), (0.9, 0.15), (0.5, 0.5), (0.1, 0.85), (0.9, 0.85)]
            .into_iter()
            .map(move |(x, y)| (from.0 + (to.0 - from.0) * x, from.1 + (to.1 - from.1) * y))
    }

    /// Points just outside the stroke, the veil and the callout, on every side of each.
    fn beside(&self) -> Vec<(f64, f64)> {
        let mut points = Vec::new();
        for [from, to] in [self.stroke(), self.veil()] {
            let middle = ((from.0 + to.0) / 2.0, (from.1 + to.1) / 2.0);
            points.extend([(from.0 - 16.0, middle.1), (to.0 + 16.0, middle.1)]);
            points.extend([(middle.0, from.1 - 16.0), (middle.0, to.1 + 16.0)]);
        }
        let (x, y) = self.callout();
        points.extend([(x - 12.0, y + 8.0), (x + 20.0, y - 12.0), (x + 20.0, y + 44.0)]);
        points
    }

    fn callout_pixels(&self, view: &View<'_>) -> usize {
        let (x, y) = self.callout();
        let text = |p: Rgb| p.b > 150 && p.g > 100 && p.r < 140;
        (0..32)
            .flat_map(|dy| (0..130).map(move |dx| (x + f64::from(dx), y + f64::from(dy))))
            .filter(|&at| text(view.pixel(at)))
            .count()
    }

    /// Whether `view` shows the drawings where they belong, each exactly once.
    fn drawn(&self, view: &View<'_>) -> Result<(), String> {
        self.drawn_on(view, PAPER)
    }

    fn drawn_on(&self, view: &View<'_>, paper: Rgb) -> Result<(), String> {
        self.stroke_points().try_for_each(|at| view.expect("the stroke", at, INK))?;
        let once = blend(paper, Rgb::GREEN, VEIL_ALPHA);
        self.veil_points().try_for_each(|at| view.expect("the veil blended once", at, once))?;
        self.beside().into_iter().try_for_each(|at| view.expect("the app beside the drawings", at, paper))?;
        let text = self.callout_pixels(view);
        if text >= 40 { Ok(()) } else { Err(format!("only {text} callout pixels at {:?}", self.callout())) }
    }

    /// Whether `view` shows the app alone where the drawings would be.
    fn absent(&self, view: &View<'_>) -> Result<(), String> {
        let places = self.stroke_points().chain(self.veil_points()).chain(self.beside());
        places.into_iter().try_for_each(|at| view.expect("the app alone", at, PAPER))?;
        let text = self.callout_pixels(view);
        if text == 0 { Ok(()) } else { Err(format!("{text} callout pixels left")) }
    }
}

async fn until<T>(what: &str, mut check: impl FnMut() -> Result<T, String>) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        match check() {
            Ok(found) => return found,
            Err(last) if Instant::now() > deadline => panic!("timed out waiting for {what}: {last}"),
            Err(_) => sleep(POLL).await,
        }
    }
}

/// Waits until the composited screen passes `check`, then requires it to keep passing.
async fn screen(what: &str, picture: (f64, f64), area: Area, check: impl Fn(&View<'_>) -> Result<(), String>) {
    let look = || check(&View::within(&screenshot(), picture, area));
    until(&format!("{what} on the screen"), look).await;
    let held = Instant::now();
    while held.elapsed() < HOLD {
        if let Err(last) = look() {
            panic!("the screen stopped showing {what}: {last}");
        }
        sleep(POLL).await;
    }
    report!("screen: {what} held for {HOLD:?}");
}

fn whole_screen() -> Area {
    let (width, height) = screen_size();
    (0, 0, width, height)
}

/// Opens the app over the middle of the screen and gives it the focus with a click.
async fn focused_app() -> App {
    let (width, height) = screen_size();
    let area = (width / 8, height / 5, width * 3 / 4, height * 3 / 5);
    let app = App::open(area, PAPER, false);
    let corner = (area.0 + 8, area.1 + 8);
    app.bring_forward();
    until("the app window on top", || app.is_hit_at(corner).then_some(()).ok_or("another window is".into())).await;
    click(corner);
    until("the first click and the focus", || {
        let received = app.received();
        (app.is_foreground() && received.clicks == [corner]).then_some(()).ok_or(format!("{received:?}"))
    })
    .await;
    app
}

#[tokio::test]
#[ignore = "needs a visible desktop, run only on a disposable Windows desktop"]
async fn windows_doctor_reports_the_overlay_as_available() {
    let config = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_opendyv"))
        .args(["doctor", "--json"])
        .env("OPENDYV_CONFIG_DIR", config.path())
        .env("OPENDYV_NO_UPDATE_CHECK", "1")
        .output();
    let output = timeout(WAIT, output).await.unwrap().unwrap();
    let doctor: Value = serde_json::from_slice(&output.stdout).unwrap();
    let expected = json!({"status": "available", "backend": "win32"});
    assert_eq!(doctor["platform"]["desktop_annotations"], expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "captures the primary display, run only on a disposable Windows desktop"]
async fn windows_desktop_streams_decodable_video_and_stops() {
    let _desktop = DESKTOP.lock().await;
    let session = Session::start(&[]).await;
    let seen = session.peer.observation();
    assert_eq!(seen.video.len(), 1);
    let video = &seen.video[0];
    assert!(video.mime_type.eq_ignore_ascii_case("video/H264"));
    assert!(video.keyframes > 0);
    assert_eq!(video.error_count, 0);
    assert!(video.dimensions.is_some_and(|(w, h)| (1..=640).contains(&w) && h > 0));
    assert!(seen.audio.is_empty());
    session.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "draws on the primary display and sends input, run only on a disposable Windows desktop"]
async fn windows_annotations_show_over_an_app_and_leave_it_the_input() {
    let _desktop = DESKTOP.lock().await;
    let app = focused_app().await;
    let mut session = Session::start(&[]).await;
    let (picture, area) = (session.picture(), whole_screen());
    assert_ne!((picture.0 as i32, picture.1 as i32), (area.2, area.3), "the picture has to be scaled");
    let overlay = Overlay::find().expect("no overlay window");
    assert_eq!((overlay.process, overlay.area), (session.process(), area));
    assert!(session.logged("Opened a window over the shared display for annotations (win32)"));

    let before = Drawing { picture };
    screen("no drawing before any was sent", picture, area, |view| before.absent(view)).await;
    session.video("no drawing before any was sent", |view| before.absent(view)).await;

    let drawing = session.draw().await;
    screen("the drawings once", picture, area, |view| drawing.drawn(view)).await;
    session.video("the drawings once", |view| drawing.drawn(view)).await;
    let plain = drawing.drawn(&View::within(&plain_screenshot(), picture, area));
    report!("a plain SRCCOPY copy of the screen holds the overlay window: {plain:?}");
    assert!(app.is_foreground(), "drawing took the foreground");
    assert_eq!(app.received().focus_lost, 0, "drawing took the focus");

    let target = {
        let frame = screenshot();
        let view = View::within(&frame, picture, area);
        let [from, to] = drawing.stroke();
        view.screen_point(((from.0 + to.0) / 2.0, from.1))
    };
    let sent = app.received();
    session.command(&[json!({"type": "click", "x": drawing.stroke()[0].0, "y": drawing.stroke()[0].1})]).await;
    sleep(Duration::from_millis(300)).await;
    assert_eq!(app.received(), sent, "a dry run sent the app input");
    assert!(app.is_hit_at(target), "the overlay window takes the pointer");
    click(target);
    press(KEY_A);
    until("the click and the key in the app", || {
        let received = app.received();
        let passed = received.clicks.last() == Some(&target) && received.clicks.len() == 2 && received.keys == [KEY_A];
        passed.then_some(()).ok_or(format!("{received:?}"))
    })
    .await;
    assert!(app.is_foreground() && app.received().focus_lost == 0, "the click on the drawing moved the focus");
    screen("the drawings after the click", picture, area, |view| drawing.drawn(view)).await;

    session.clear().await;
    screen("the app after a clear", picture, area, |view| drawing.absent(view)).await;
    session.video("the app after a clear", |view| drawing.absent(view)).await;
    assert!(Overlay::find().is_some(), "a clear closed the window");

    let again = session.draw().await;
    screen("the drawings again", picture, area, |view| again.drawn(view)).await;
    let white = Rgb::new(208, 208, 208);
    let (width, height) = screen_size();
    let front = App::open((width / 8, height / 5, width * 3 / 4, height * 3 / 5), white, true);
    front.bring_forward();
    screen("the drawings over a new always-on-top app", picture, area, |view| again.drawn_on(view, white)).await;
    drop(front);
    app.bring_forward();
    screen("the drawings before shutdown", picture, area, |view| again.drawn(view)).await;

    session.finish().await;
    screen("the app after shutdown", picture, area, |view| again.absent(view)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "draws on the primary display and sends input, run only on a disposable Windows desktop"]
async fn windows_annotations_stay_in_the_video_when_the_overlay_is_off_or_lost() {
    let _desktop = DESKTOP.lock().await;
    let app = focused_app().await;
    let area = whole_screen();

    let mut session = Session::start(&["--no-desktop-overlay"]).await;
    let picture = session.picture();
    let drawing = session.draw().await;
    session.video("the drawings once with the overlay off", |view| drawing.drawn(view)).await;
    screen("the app alone with the overlay off", picture, area, |view| drawing.absent(view)).await;
    assert_eq!(Overlay::find(), None);
    let off = "Annotations stay off your screen (--no-desktop-overlay); only the shared video shows them";
    assert!(session.logged(off));
    session.finish().await;

    let mut session = Session::start(&[]).await;
    let drawing = session.draw().await;
    screen("the drawings once before the loss", picture, area, |view| drawing.drawn(view)).await;
    session.video("the drawings once before the loss", |view| drawing.drawn(view)).await;
    Overlay::find().expect("no overlay window").close();
    screen("the app alone after the loss", picture, area, |view| drawing.absent(view)).await;
    session
        .wait_logged(
            "Annotations stay off your screen (the window closed: the overlay window was closed); only the shared \
             video shows them",
        )
        .await;
    session.video("the drawings once after the loss", |view| drawing.drawn(view)).await;
    session.clear().await;
    session.video("the app after a clear without the window", |view| drawing.absent(view)).await;
    session.finish().await;
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "draws on the primary display and sends input, run only on a disposable Windows desktop"]
async fn windows_privacy_masks_cover_annotations_in_the_video_only() {
    let _desktop = DESKTOP.lock().await;
    let app = focused_app().await;
    let mut session = Session::start(&["--mask-region", "0.22,0.47,0.26,0.21"]).await;
    let (picture, area) = (session.picture(), whole_screen());
    let drawing = session.draw().await;
    screen("the drawings once under a mask", picture, area, |view| drawing.drawn(view)).await;
    session
        .video("the stroke once and the veil masked", |view| {
            drawing.stroke_points().try_for_each(|at| view.expect("the stroke", at, INK))?;
            let [from, to] = drawing.veil();
            [(0.02, 0.05), (0.98, 0.05), (0.02, 0.95), (0.98, 0.95)].into_iter().try_for_each(|(x, y)| {
                let at = (from.0 + (to.0 - from.0) * x, from.1 + (to.1 - from.1) * y);
                view.expect("the mask over the veil", at, Rgb::BLACK)
            })
        })
        .await;
    session.finish().await;
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "draws on the primary display and sends input, run only on a disposable Windows desktop"]
async fn windows_annotations_follow_an_app_lens() {
    let _desktop = DESKTOP.lock().await;
    let (width, height) = screen_size();
    let (x, y, w, h) = (width / 10, height / 8, width / 2, height / 2);
    let _behind = App::open(whole_screen(), PAPER, false);
    let app = App::open((x, y, w, h), PAPER, false);
    app.bring_forward();
    let mut session = Session::start(&["--app-lens", &format!("window={}", app.id())]).await;
    let picture = session.picture();
    let drawing = session.draw().await;
    screen("the drawings over the lens", picture, (x, y, w, h), |view| drawing.drawn(view)).await;
    session.video("the drawings once in the lens", |view| drawing.drawn(view)).await;

    let moved = (x + width / 5, y + height / 6);
    app.move_to(moved);
    screen("the drawings over the moved lens", picture, (moved.0, moved.1, w, h), |view| drawing.drawn(view)).await;
    session.video("the drawings once in the moved lens", |view| drawing.drawn(view)).await;

    app.minimize(true);
    let paused = "nothing over the window behind a paused lens";
    screen(paused, picture, (moved.0, moved.1, w, h), |view| drawing.absent(view)).await;
    session
        .video("a paused lens without the app or the drawings", |view| {
            drawing.stroke_points().try_for_each(|at| view.expect("the pause curtain", at, Rgb::BLACK))
        })
        .await;
    assert_eq!(Overlay::find().map(|overlay| overlay.area), Some(whole_screen()), "the overlay left its display");

    app.minimize(false);
    app.bring_forward();
    screen("the drawings over the restored lens", picture, (moved.0, moved.1, w, h), |view| drawing.drawn(view)).await;
    session.video("the drawings once in the restored lens", |view| drawing.drawn(view)).await;

    drop(app);
    let lost = "nothing over the window behind a closed lens target";
    screen(lost, picture, (moved.0, moved.1, w, h), |view| drawing.absent(view)).await;
    session.finish().await;
}
