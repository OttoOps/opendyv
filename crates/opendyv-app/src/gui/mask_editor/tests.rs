use std::path::PathBuf;
use std::sync::{OnceLock, mpsc};
use std::time::Instant;

use egui::{Event, FullOutput, Key, Modifiers, PointerButton, Shape};
use opendyv_platform::{
    AnnotationCapability, DesktopCommandExecutor, DisplayInfo, ExecutorConfig, FOCUS_SETTLE, H264ScreenCapturer,
    InputPrivacy, OverlayState, PolicyOrigin, PrivacyPolicyHandle, Selection, Shield, screen_selection,
    staleness_limit,
};

use super::*;
use crate::preferences::{LauncherMasks, Preferences, PrivacyOptions};
use crate::runner::SessionPrivacy;

const SCREEN: Vec2 = vec2(520.0, 900.0);
const FPS: u32 = 4;

fn display() -> DisplayInfo {
    DisplayInfo {
        id: 1,
        name: "Test-1".into(),
        x: 0,
        y: 0,
        width: 320,
        height: 200,
        scale_factor: 1.0,
        is_primary: true,
    }
}

fn button(pos: Pos2, pressed: bool) -> Event {
    Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE }
}

struct Harness {
    _dir: tempfile::TempDir,
    path: PathBuf,
    ctx: egui::Context,
    panel: Panel,
    cli: CliPrivacy,
    editor: MaskEditor,
    launcher: Launcher,
    masks: Arc<LauncherMasks>,
    session: Option<SessionPrivacy>,
}

impl Harness {
    fn before(cli: CliPrivacy) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config/preferences.json");
        Preferences::default().save(&path).unwrap();
        let masks = Arc::<LauncherMasks>::default();
        let panel = Panel::loaded(path.clone(), &cli, None, Arc::clone(&masks));
        let mut editor = MaskEditor { open: true, ..MaskEditor::default() };
        editor.screen.probe = screen::Probe::Known(None, Err("no desktop in tests".into()), Instant::now());
        let launcher = Launcher { display: Some(vec2(320.0, 200.0)), ..Launcher::default() };
        Self { _dir: dir, path, ctx: egui::Context::default(), panel, cli, editor, launcher, masks, session: None }
    }

    async fn during(cli: CliPrivacy) -> Self {
        let mut harness = Self::before(cli);
        harness.connect().await;
        harness
    }

    async fn connect(&mut self) {
        let slot = Arc::new(OnceLock::new());
        let options = PrivacyOptions {
            cli: self.cli.clone(),
            preferences: Some(Preferences::load(&self.path).unwrap().unwrap()),
            launcher_policy: Some(Arc::clone(&slot)),
            launcher_masks: Some(Arc::clone(&self.masks)),
            ..PrivacyOptions::default()
        };
        let session = SessionPrivacy::bind(&options, Err("no tracker".into()), &display(), FPS).await.unwrap();
        self.panel = Panel::loaded(self.path.clone(), &self.cli, Some(slot), Arc::clone(&self.masks));
        self.session = Some(session);
        self.launcher.sharing = true;
        self.editor.screen.probe =
            screen::Probe::Known(Some(display()), Err("no desktop in tests".into()), Instant::now());
    }

    /// Lets the on-screen tools run, or refuses them for `reason`, on the display a session
    /// captures.
    fn screen_tools(&mut self, reason: Option<&str>) {
        let key = self.session.as_ref().map(|_| display());
        let capability = match reason {
            None => AnnotationCapability::Available { backend: "x11".into() },
            Some(reason) => AnnotationCapability::Unavailable { reason: reason.into() },
        };
        self.editor.screen.probe = screen::Probe::Known(key, Ok((display(), capability)), Instant::now());
    }

    /// Ends an on-screen selection as the selector would, and lets the editor take it.
    fn select_on_screen(&mut self, selection: Selection) {
        self.editor.screen.selected = Some(selection);
        self.frame(vec![]);
        self.frame(vec![]);
    }

    fn runner(&self) -> PrivacyPolicyHandle {
        self.session.as_ref().expect("a session").input(FPS).provider.policy().clone()
    }

    fn frame(&mut self, events: Vec<Event>) -> (FullOutput, Option<Rect>) {
        let input =
            egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, SCREEN)), events, ..Default::default() };
        let mut canvas = None;
        let mut output = self.ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                canvas = self.editor.ui(ui, &mut self.panel, &self.cli, self.launcher);
            });
        });
        output.textures_delta.clear();
        (output, canvas)
    }

    fn canvas(&mut self) -> Rect {
        self.frame(vec![]);
        self.frame(vec![]).1.expect("the editor drew its canvas")
    }

    fn at(&mut self, x: f32, y: f32) -> Pos2 {
        let canvas = self.canvas();
        canvas.min + vec2(x, y) * canvas.size()
    }

    fn state(&mut self) -> Arc<PrivacyPolicyState> {
        match self.panel.policy(&self.cli) {
            Access::Ready(policy) => policy.state(),
            _ => panic!("the policy did not load"),
        }
    }

    fn regions(&mut self) -> Vec<RegionMask> {
        self.state().policy().regions.clone()
    }

    fn click(&mut self, at: Pos2) {
        self.frame(vec![Event::PointerMoved(at)]);
        self.frame(vec![button(at, true)]);
        self.frame(vec![button(at, false)]);
        self.frame(vec![]);
    }

    fn right_click(&mut self, pos: Pos2) {
        let button = |pressed| Event::PointerButton {
            pos,
            button: PointerButton::Secondary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        self.frame(vec![Event::PointerMoved(pos)]);
        self.frame(vec![button(true)]);
        self.frame(vec![button(false)]);
        self.frame(vec![]);
    }

    fn drag(&mut self, from: Pos2, to: Pos2, escape: bool) {
        self.frame(vec![Event::PointerMoved(from)]);
        self.frame(vec![button(from, true)]);
        self.frame(vec![Event::PointerMoved(from + (to - from) * 0.5)]);
        self.frame(vec![Event::PointerMoved(to)]);
        if escape {
            let key = Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            };
            self.frame(vec![key]);
        }
        self.frame(vec![button(to, false)]);
        self.frame(vec![]);
    }

    fn find(&mut self, text: &str) -> Option<Rect> {
        self.frame(vec![]);
        self.frame(vec![]).0.shapes.iter().find_map(|shape| match &shape.shape {
            Shape::Text(label) if label.galley.text() == text => Some(label.visual_bounding_rect()),
            _ => None,
        })
    }

    fn press(&mut self, text: &str) {
        let pos = self.find(text).unwrap_or_else(|| panic!("no {text}, error {:?}", self.editor.error)).center();
        let button =
            |pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
        self.frame(vec![Event::PointerMoved(pos), button(true)]);
        self.frame(vec![button(false)]);
        self.frame(vec![]);
    }

    fn pictures(&mut self) -> Vec<egui::TextureId> {
        self.frame(vec![]);
        let shapes = self.frame(vec![]).0.shapes;
        shapes
            .into_iter()
            .filter_map(|shape| match shape.shape {
                Shape::Mesh(mesh) if mesh.texture_id != egui::TextureId::default() => Some(mesh.texture_id),
                _ => None,
            })
            .collect()
    }
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 0.01
}

fn rect_near(rect: &NormalizedRect, [x, y, w, h]: [f64; 4]) -> bool {
    close(rect.x(), x) && close(rect.y(), y) && close(rect.width(), w) && close(rect.height(), h)
}

#[test]
fn projection_fits_the_display_and_round_trips_across_aspect_ratios() {
    let bounds = Rect::from_min_size(pos2(10.0, 20.0), vec2(400.0, 300.0));
    let rect = NormalizedRect::new(0.1, 0.2, 0.3, 0.4).unwrap();
    for size in [vec2(1920.0, 1080.0), vec2(1080.0, 1920.0), vec2(1000.0, 1000.0), vec2(3440.0, 1440.0)] {
        let canvas = fit(bounds, size);
        assert!(bounds.expand(0.01).contains_rect(canvas), "{size:?}");
        assert!((canvas.aspect_ratio() - size.x / size.y).abs() < 0.001, "{size:?}");
        assert!((canvas.center() - bounds.center()).length() < 0.001, "{size:?}");
        assert!(close(f64::from(canvas.width()), 400.0) || close(f64::from(canvas.height()), 300.0), "{size:?}");
        let shown = project(canvas, &rect);
        let back = unit_rect(to_unit(canvas, shown.min), to_unit(canvas, shown.max)).unwrap();
        assert!(rect_near(&back, [0.1, 0.2, 0.3, 0.4]), "{size:?}: {back:?}");
        assert_eq!(to_unit(canvas, canvas.min - vec2(50.0, 50.0)), Pos2::ZERO);
        assert_eq!(to_unit(canvas, canvas.max + vec2(50.0, 50.0)), pos2(1.0, 1.0));
    }
}

#[test]
fn grips_pick_the_nearest_edges_and_the_body_moves() {
    let rect = Rect::from_min_size(pos2(100.0, 100.0), vec2(100.0, 50.0));
    assert_eq!(grip(rect, pos2(150.0, 125.0)), Some(Grip::default()));
    assert_eq!(grip(rect, pos2(98.0, 102.0)), Some(Grip { left: true, top: true, ..Grip::default() }));
    assert_eq!(grip(rect, pos2(203.0, 150.0)), Some(Grip { right: true, bottom: true, ..Grip::default() }));
    assert_eq!(grip(rect, pos2(150.0, 97.0)), Some(Grip { top: true, ..Grip::default() }));
    assert_eq!(grip(rect, pos2(220.0, 125.0)), None);
    let thin = Rect::from_min_size(pos2(0.0, 0.0), vec2(4.0, 40.0));
    assert_eq!(grip(thin, pos2(1.0, 20.0)), Some(Grip { left: true, ..Grip::default() }));
}

#[test]
fn a_drag_under_the_threshold_or_cancelled_with_esc_draws_nothing() {
    let mut harness = Harness::before(CliPrivacy::default());
    let revision = harness.state().revision();
    let from = harness.at(0.2, 0.2);
    harness.drag(from, from + vec2(MIN_DRAG - 1.0, 40.0), false);
    harness.drag(from, from + vec2(40.0, MIN_DRAG - 1.0), false);
    assert!(harness.regions().is_empty(), "{:?}", harness.regions());
    let to = harness.at(0.8, 0.8);
    harness.drag(from, to, true);
    assert!(harness.regions().is_empty() && harness.editor.drag.is_none());
    assert_eq!(harness.state().revision(), revision);
    harness.drag(from, from + vec2(MIN_DRAG, MIN_DRAG), false);
    assert_eq!(harness.regions().len(), 1, "a drag at the threshold draws a zone");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dragging_during_a_session_masks_the_next_frame_behind_a_keyframe_and_blocks_input_there() {
    let mut harness = Harness::during(CliPrivacy::default()).await;
    let runner = harness.runner();
    let provider = harness.session.as_ref().unwrap().input(FPS).provider;
    let mut capture =
        H264ScreenCapturer::from_rgba_frames(display(), vec![vec![200; 320 * 200 * 4]; 4], 320, FPS).unwrap();
    capture.set_privacy(Arc::clone(&provider));
    assert!(capture.capture_and_encode().unwrap().is_keyframe);
    assert!(!capture.capture_and_encode().unwrap().is_keyframe);
    let (revision, epoch) = (runner.load().revision(), runner.health().protect_epoch());

    let (from, to) = (harness.at(0.25, 0.25), harness.at(0.75, 0.5));
    harness.drag(from, to, false);
    let state = runner.load();
    let [zone] = state.policy().regions.as_slice() else { panic!("{:?}", state.policy().regions) };
    assert!(rect_near(&zone.rect, [0.25, 0.25, 0.5, 0.25]), "{zone:?}");
    assert_eq!((zone.kind, zone.scope, zone.display.as_deref()), (RegionKind::Exclude, RuleScope::Session, None));
    assert_eq!(state.revision(), revision + 1);
    assert!(runner.health().protect_epoch() > epoch);
    assert_eq!(harness.masks.regions(), std::slice::from_ref(zone), "the launcher keeps the zone for the next session");

    let frame = capture.capture_and_encode().unwrap();
    assert!(frame.is_keyframe, "the first frame after the edit is an IDR");
    let mask = runner.health().frame_mask().expect("the frame went through the masker");
    assert!(mask.masks_point(160.0, 75.0) && !mask.masks_point(160.0, 150.0));
    assert_eq!(mask.protect_epoch, runner.health().protect_epoch());

    let config = ExecutorConfig {
        display: display(),
        dry_run: true,
        ghost: None,
        force_backend: None,
        privacy: Some(InputPrivacy { provider, max_snapshot_age: staleness_limit(FPS), settle: FOCUS_SETTLE }),
    };
    let executor = DesktopCommandExecutor::new(config, Arc::new(OverlayState::new())).unwrap();
    let click = |x: u32, y: u32| serde_json::json!({ "type": "click", "x": x, "y": y });
    let inside = executor.execute("inside", &serde_json::from_value(click(160, 75)).unwrap()).await;
    assert_eq!(inside.error.as_deref(), Some("blocked_by_privacy_policy:masked_region"), "{inside:?}");
    let outside = executor.execute("outside", &serde_json::from_value(click(160, 150)).unwrap()).await;
    assert!(outside.ok, "{outside:?}");

    harness.press("Invert");
    assert_eq!(runner.load().policy().regions[0].kind, RegionKind::Spotlight);
    assert!(capture.capture_and_encode().unwrap().is_keyframe, "the inverted mask starts with an IDR");
    let mask = runner.health().frame_mask().expect("the frame went through the masker");
    assert!(mask.masks_point(160.0, 150.0) && !mask.masks_point(160.0, 75.0), "the spotlight hides what lies outside");
    let outside = executor.execute("outside", &serde_json::from_value(click(160, 150)).unwrap()).await;
    assert_eq!(outside.error.as_deref(), Some("blocked_by_privacy_policy:outside_geofence"), "{outside:?}");
    let inside = executor.execute("inside", &serde_json::from_value(click(160, 75)).unwrap()).await;
    assert!(inside.ok, "{inside:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_zone_reveals_from_the_canvas_its_list_entry_and_its_buttons() {
    let mut harness = Harness::during(CliPrivacy::default()).await;
    let (from, to) = (harness.at(0.25, 0.25), harness.at(0.75, 0.5));
    harness.drag(from, to, false);
    let runner = harness.runner();
    let zone = runner.load().policy().regions[0].clone();
    let before = std::fs::read(&harness.path).unwrap();
    let executor = {
        let provider = harness.session.as_ref().unwrap().input(FPS).provider;
        let config = ExecutorConfig {
            display: display(),
            dry_run: true,
            ghost: None,
            force_backend: None,
            privacy: Some(InputPrivacy { provider, max_snapshot_age: staleness_limit(FPS), settle: FOCUS_SETTLE }),
        };
        DesktopCommandExecutor::new(config, Arc::new(OverlayState::new())).unwrap()
    };
    let inside = serde_json::json!({ "type": "click", "x": 160, "y": 75 });

    let canvas = harness.at(0.5, 0.4);
    let label = harness.find("Exclude · this session").map(|rect| rect.center());
    for open in [Some(canvas), label, None] {
        match open {
            Some(at) => harness.right_click(at),
            None => {
                harness.editor.selected = Some(zone.id.clone());
                harness.press("Reveal");
            }
        }
        assert!(harness.find("Reveal until its window loses focus").is_none(), "no tracker reports focus here");
        harness.press("Reveal for 60 seconds");
        assert_eq!(harness.editor.error, None);
        assert_eq!(runner.load().policy().regions, std::slice::from_ref(&zone), "the policy keeps the zone");
        let shown = executor.execute("shown", &serde_json::from_value(inside.clone()).unwrap()).await;
        assert!(shown.ok, "{shown:?}");
        harness.right_click(canvas);
        harness.press("Mask again now");
        let masked = executor.execute("masked", &serde_json::from_value(inside.clone()).unwrap()).await;
        assert_eq!(masked.error.as_deref(), Some("blocked_by_privacy_policy:masked_region"), "{masked:?}");
        harness.editor.selected = None;
    }
    assert_eq!(harness.regions(), std::slice::from_ref(&zone));
    assert_eq!(std::fs::read(&harness.path).unwrap(), before, "a reveal is never saved");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_canvas_offers_no_reveal_without_a_session_for_a_launch_flag_or_for_a_spotlight() {
    let mut before = Harness::before(CliPrivacy::default());
    let (from, to) = (before.at(0.25, 0.25), before.at(0.75, 0.5));
    before.drag(from, to, false);

    let rect = NormalizedRect::new(0.25, 0.25, 0.5, 0.25).unwrap();
    let flag = new_region("cli-box".into(), rect);
    let cli = CliPrivacy { profile: None, restrictions: vec![PolicyEdit::AddRegion(flag)] };
    let locked = Harness::during(cli).await;

    let spotlight = Harness::during(CliPrivacy::default()).await;
    let zone = RegionMask { kind: RegionKind::Spotlight, ..new_region("light".into(), rect) };
    spotlight.runner().update(PolicyEdit::AddRegion(zone), PolicyOrigin::Session).unwrap();

    for (mut harness, reason) in [
        (before, "Start a session to reveal a mask for a while"),
        (locked, "🔒 Locked by launch flag"),
        (spotlight, "Only an enabled Exclude zone hides its area"),
    ] {
        let at = harness.at(0.5, 0.4);
        harness.right_click(at);
        assert!(harness.find(reason).is_some(), "{reason}");
        assert!(harness.find("Reveal for 15 seconds").is_none(), "{reason}");
        assert_eq!(harness.regions().len(), 1, "a right-click draws nothing");
    }
}

async fn edits_round_trip(harness: &mut Harness, live: bool) {
    let (from, to) = (harness.at(0.1, 0.1), harness.at(0.3, 0.3));
    harness.drag(from, to, false);
    let id = harness.regions()[0].id.clone();
    assert!(rect_near(&harness.regions()[0].rect, [0.1, 0.1, 0.2, 0.2]));

    let (from, to) = (harness.at(0.2, 0.2), harness.at(0.4, 0.3));
    harness.click(from);
    harness.drag(from, to, false);
    assert!(rect_near(&harness.regions()[0].rect, [0.3, 0.2, 0.2, 0.2]), "moved: {:?}", harness.regions());

    let (from, to) = (harness.at(0.5, 0.4), harness.at(0.6, 0.6));
    harness.drag(from, to, false);
    assert!(rect_near(&harness.regions()[0].rect, [0.3, 0.2, 0.3, 0.4]), "resized: {:?}", harness.regions());

    let (from, to) = (harness.at(0.45, 0.4), harness.at(0.95, 0.95));
    harness.drag(from, to, false);
    assert!(
        rect_near(&harness.regions()[0].rect, [0.7, 0.6, 0.3, 0.4]),
        "kept on the display: {:?}",
        harness.regions()
    );

    harness.press("Enabled");
    assert!(!harness.regions()[0].enabled);
    harness.press("Enabled");
    assert!(harness.regions()[0].enabled);

    harness.press("Invert");
    assert_eq!(harness.regions()[0].kind, RegionKind::Spotlight);
    harness.press("Invert");
    assert_eq!(harness.regions()[0].kind, RegionKind::Exclude);

    harness.editor.name = "Chat".into();
    harness.press("Rename");
    assert_eq!(harness.regions()[0].label, "Chat");

    harness.press("Save to Preferences");
    assert!(harness.editor.undo.is_empty(), "an undo would shadow the saved zone with a session override");
    let saved = harness.regions()[0].clone();
    assert_eq!((saved.id.as_str(), saved.scope), (id.as_str(), RuleScope::Persistent));
    let disk = Preferences::load(&harness.path).unwrap().unwrap();
    let profile = disk.profile(&disk.active_profile).unwrap();
    let [on_disk] = profile.regions.as_slice() else { panic!("{:?}", profile.regions) };
    let r = &saved.rect;
    assert!(rect_near(&on_disk.rect, [r.x(), r.y(), r.width(), r.height()]), "{on_disk:?}");
    assert_eq!(RegionMask { rect: saved.rect, ..on_disk.clone() }, saved);
    assert!(harness.masks.regions().is_empty(), "a saved zone leaves the launcher's session zones");
    if live {
        assert_eq!(harness.runner().load().policy().regions, [saved]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn move_resize_toggle_invert_rename_and_save_work_before_and_during_a_session() {
    let mut before = Harness::before(CliPrivacy::default());
    edits_round_trip(&mut before, false).await;
    let mut during = Harness::during(CliPrivacy::default()).await;
    edits_round_trip(&mut during, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_and_undo_restore_zones_and_the_next_session_starts_with_them() {
    let mut harness = Harness::before(CliPrivacy::default());
    let (from, to) = (harness.at(0.1, 0.1), harness.at(0.4, 0.4));
    harness.drag(from, to, false);
    let zone = harness.regions()[0].clone();
    harness.click(from + (to - from) * 0.5);
    harness.press("Delete");
    assert!(harness.regions().is_empty() && harness.masks.regions().is_empty());
    harness.press("Undo");
    assert_eq!(harness.regions(), std::slice::from_ref(&zone));
    assert_eq!(harness.masks.regions(), std::slice::from_ref(&zone));

    harness.connect().await;
    assert_eq!(
        harness.runner().load().policy().regions,
        std::slice::from_ref(&zone),
        "the session starts with the zone"
    );
    let (from, to) = (harness.at(0.25, 0.25), harness.at(0.6, 0.6));
    harness.click(from);
    harness.drag(from, to, false);
    assert_eq!(harness.runner().load().policy().regions.len(), 1);
    assert_ne!(harness.runner().load().policy().regions[0].rect, zone.rect);
    harness.press("Undo");
    assert_eq!(harness.runner().load().policy().regions, std::slice::from_ref(&zone));
    harness.press("Undo");
    assert!(harness.runner().load().policy().regions.is_empty(), "undo removes the zone the drag drew");
    assert!(harness.masks.regions().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zones_from_launch_flags_stay_locked_and_new_zones_can_be_saved() {
    let flag = RegionMask {
        kind: RegionKind::Spotlight,
        ..new_region("cli-box".into(), NormalizedRect::new(0.0, 0.0, 0.5, 0.5).unwrap())
    };
    let cli = CliPrivacy { profile: None, restrictions: vec![PolicyEdit::AddRegion(flag.clone())] };
    let mut harness = Harness::before(cli);
    assert!(harness.state().is_locked(&PolicyLock::Region("cli-box".into())));
    assert!(harness.find("Spotlight").is_some());
    harness.editor.spotlight = true;
    harness.frame(vec![]);
    assert!(!harness.editor.spotlight, "a spotlight flag locks the spotlight tool");

    harness.editor.save = true;
    let (from, to) = (harness.at(0.1, 0.1), harness.at(0.3, 0.3));
    harness.drag(from, to, false);
    let regions = harness.regions();
    assert_eq!(regions.len(), 2, "dragging on a locked zone draws a new one: {regions:?}");
    assert!(regions.contains(&flag));
    let drawn = regions.iter().find(|r| r.id != "cli-box").unwrap();
    assert_eq!(drawn.scope, RuleScope::Persistent);
    let disk = Preferences::load(&harness.path).unwrap().unwrap();
    assert_eq!(disk.profile(&disk.active_profile).unwrap().regions, std::slice::from_ref(drawn));

    harness.editor.selected = Some("cli-box".into());
    harness.press("Delete");
    assert!(harness.regions().contains(&flag), "the flag's zone cannot be deleted");
    harness.press("Invert");
    assert!(harness.regions().contains(&flag), "invert leaves the flag's zone alone");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_snapshot_stays_hidden_while_sharing_even_with_the_launcher_masked() {
    let mut harness = Harness::before(CliPrivacy::default());
    let picture = DisplayStill { display: display(), width: 32, height: 20, rgba: vec![200; 32 * 20 * 4] };
    harness.editor.set_still(&harness.ctx, picture);
    let still = harness.pictures();
    assert_eq!(still.len(), 1);
    harness.editor.model_view = true;
    let model = harness.pictures();
    assert_eq!(model.len(), 1);
    assert_ne!(model, still, "the model's view is a masked copy");

    harness.connect().await;
    assert!(harness.pictures().is_empty(), "a shared screen would show the launcher's copy of it");
    assert!(harness.find(SHARING_HIDES).is_some());
    harness.runner().update(PolicyEdit::SetShield(Shield::MaskSelf, true), PolicyOrigin::Profile).unwrap();
    assert!(harness.pictures().is_empty(), "turning the shield off would publish before the next GUI frame");
    harness.launcher.sharing = false;
    assert_eq!(harness.pictures().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drag_inside_a_zone_draws_a_new_one_until_that_zone_is_selected() {
    let mut harness = Harness::before(CliPrivacy::default());
    harness.editor.spotlight = true;
    let (from, to) = (harness.at(0.05, 0.05), harness.at(0.95, 0.95));
    harness.drag(from, to, false);
    let spotlight = harness.regions()[0].clone();
    assert_eq!(harness.editor.selected, None, "a new zone is not selected");
    harness.editor.spotlight = false;
    let (from, to) = (harness.at(0.3, 0.3), harness.at(0.5, 0.5));
    harness.drag(from, to, false);
    let regions = harness.regions();
    assert_eq!(regions.len(), 2, "an exclusion drawn inside the spotlight: {regions:?}");
    assert_eq!(regions[0], spotlight);
    assert_eq!(regions[1].kind, RegionKind::Exclude);

    let (from, to) = (harness.at(0.2, 0.8), harness.at(0.25, 0.85));
    harness.click(from);
    assert_eq!(harness.editor.selected.as_deref(), Some(spotlight.id.as_str()));
    harness.drag(from, to, false);
    assert_eq!(harness.regions().len(), 2, "the selected zone moves");
    assert_ne!(harness.regions()[0].rect, spotlight.rect);

    let again = harness.at(0.2, 0.8);
    harness.click(again);
    assert_eq!(harness.editor.selected, None, "a second click deselects the zone");
    let (from, to) = (harness.at(0.15, 0.15), harness.at(0.25, 0.25));
    harness.drag(from, to, false);
    assert_eq!(harness.regions().len(), 3, "a drag inside the deselected spotlight draws again");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_of_another_display_is_dropped_once_a_session_captures_a_different_one() {
    let mut harness = Harness::before(CliPrivacy::default());
    let other = DisplayInfo { id: 2, name: "Test-2".into(), x: 320, ..display() };
    let picture = DisplayStill { display: other, width: 32, height: 20, rgba: vec![200; 32 * 20 * 4] };
    harness.editor.set_still(&harness.ctx, picture);
    assert_eq!(harness.pictures().len(), 1);
    harness.connect().await;
    harness.launcher.sharing = false;
    assert!(harness.pictures().is_empty(), "the snapshot shows another display than the session's");
    assert!(harness.editor.snapshot.still().is_none());
    assert!(harness.find(OTHER_DISPLAY).is_some());
}

fn zone(id: &str, kind: RegionKind, [x, y, w, h]: [f64; 4]) -> RegionMask {
    RegionMask { kind, ..new_region(id.into(), NormalizedRect::new(x, y, w, h).unwrap()) }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inverting_mixed_zones_hides_the_whole_display_until_every_flip_lands() {
    let mut harness = Harness::during(CliPrivacy::default()).await;
    let runner = harness.runner();
    let exclusion = zone("e", RegionKind::Exclude, [0.1, 0.1, 0.4, 0.4]);
    let spotlight = zone("s", RegionKind::Spotlight, [0.3, 0.3, 0.4, 0.4]);
    for region in [&exclusion, &spotlight] {
        runner.update(PolicyEdit::AddRegion(region.clone()), PolicyOrigin::Session).unwrap();
    }
    let step = invert(&runner.load(), None, &[]);
    let (Some((first, _)), Some((last, _))) = (step.first(), step.last()) else { panic!("{step:?}") };
    let PolicyEdit::AddRegion(shield) = &first.edit else { panic!("{first:?}") };
    assert_eq!((shield.kind, shield.rect), (RegionKind::Exclude, NormalizedRect::new(0.0, 0.0, 1.0, 1.0).unwrap()));
    assert_eq!((shield.display.as_deref(), shield.enabled), (None, true));
    assert_eq!(last.edit, PolicyEdit::RemoveRegion(shield.id.clone()));
    assert_eq!(step.len(), 4, "the shield wraps both flips: {step:?}");

    let revision = runner.load().revision();
    harness.press("Invert");
    let kinds = |regions: Vec<RegionMask>| regions.into_iter().map(|r| (r.id, r.kind)).collect::<Vec<_>>();
    let flipped = vec![("e".to_owned(), RegionKind::Spotlight), ("s".to_owned(), RegionKind::Exclude)];
    assert_eq!(kinds(runner.load().policy().regions.clone()), flipped);
    assert_eq!(runner.load().revision(), revision + 4);
    assert!(harness.masks.regions().iter().all(|r| r.id != shield.id), "the shield leaves no session zone behind");

    harness.press("Undo");
    assert_eq!(runner.load().policy().regions, [exclusion, spotlight]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_forgets_edits_made_under_another_profile() {
    let mut harness = Harness::before(CliPrivacy::default());
    let (from, to) = (harness.at(0.1, 0.1), harness.at(0.3, 0.3));
    harness.drag(from, to, false);
    assert_eq!(harness.editor.undo.len(), 1);
    harness.editor.undo[0].0 = PrivacyProfile::Strict;
    harness.frame(vec![]);
    assert!(harness.editor.undo.is_empty(), "an undo would edit the active profile, not the one it came from");
    assert_eq!(harness.regions().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zones_bound_to_the_session_display_are_editable_without_a_snapshot() {
    let mut harness = Harness::during(CliPrivacy::default()).await;
    let bound =
        RegionMask { display: Some(display().name), ..zone("bound", RegionKind::Exclude, [0.1, 0.1, 0.3, 0.3]) };
    harness.runner().update(PolicyEdit::AddRegion(bound), PolicyOrigin::Session).unwrap();
    harness.press("Invert");
    assert_eq!(harness.runner().load().policy().regions[0].kind, RegionKind::Spotlight);
}

#[test]
fn drags_to_the_far_edges_and_thin_zones_keep_their_gestures() {
    assert!(unit_rect(pos2(0.2, 0.2), pos2(1.0, 1.0)).is_some(), "f32 widths overshoot the display edge");
    let thin = Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 10.0));
    assert!(grip(thin, pos2(50.0, 5.0)).unwrap().moves(), "a thin zone keeps a body to drag");
    assert!(grip(thin, pos2(50.0, 0.5)).unwrap().top);
    assert!(grip(thin, pos2(50.0, 9.5)).unwrap().bottom);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_ids_skip_zones_saved_in_other_profiles() {
    let mut harness = Harness::before(CliPrivacy::default());
    let state = harness.state();
    assert_eq!(free_id(&state, &[]), "gui-region-1");
    assert_eq!(free_id(&state, &["gui-region-1".into()]), "gui-region-2");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_model_view_shows_nothing_under_the_launcher_curtain() {
    let mut harness = Harness::before(CliPrivacy::default());
    let picture = DisplayStill { display: display(), width: 32, height: 20, rgba: vec![200; 32 * 20 * 4] };
    harness.editor.set_still(&harness.ctx, picture);
    harness.launcher.curtain = true;
    assert_eq!(harness.pictures().len(), 1, "the launcher still shows its own snapshot");
    harness.editor.model_view = true;
    assert!(harness.pictures().is_empty(), "a session started now would send only the curtain");
}

/// The display is 320 x 200, so screen pixels 80..240 x 50..100 are canvas fractions .25..75 x .25..5.
fn on_screen() -> NormalizedRect {
    screen_selection((240.0, 100.0), (80.0, 50.0), (320.0, 200.0), 1.0).expect("a drag past the threshold")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_screen_drag_adds_the_zone_a_canvas_drag_would_and_masks_the_next_frame() {
    let mut canvas = Harness::during(CliPrivacy::default()).await;
    let (from, to) = (canvas.at(0.25, 0.25), canvas.at(0.75, 0.5));
    canvas.drag(from, to, false);
    let [drawn] = canvas.regions().try_into().unwrap();

    let mut harness = Harness::during(CliPrivacy::default()).await;
    harness.screen_tools(None);
    assert!(harness.find("Draw on screen").is_some());
    let runner = harness.runner();
    let provider = harness.session.as_ref().unwrap().input(FPS).provider;
    let mut capture =
        H264ScreenCapturer::from_rgba_frames(display(), vec![vec![200; 320 * 200 * 4]; 3], 320, FPS).unwrap();
    capture.set_privacy(Arc::clone(&provider));
    assert!(capture.capture_and_encode().unwrap().is_keyframe);
    assert!(!capture.capture_and_encode().unwrap().is_keyframe);
    let (revision, epoch) = (runner.load().revision(), runner.health().protect_epoch());

    harness.select_on_screen(Selection::Drawn(on_screen()));
    let state = runner.load();
    let [zone] = state.policy().regions.as_slice() else { panic!("{:?}", state.policy().regions) };
    assert_eq!(zone.rect, NormalizedRect::new(0.25, 0.25, 0.5, 0.25).unwrap());
    assert!(rect_near(&drawn.rect, zone.rect.into()), "{drawn:?} != {zone:?}");
    assert_eq!(RegionMask { rect: drawn.rect, ..zone.clone() }, drawn, "the same zone a canvas drag adds");
    assert_eq!(state.revision(), revision + 1);
    assert!(runner.health().protect_epoch() > epoch);
    assert_eq!(harness.masks.regions(), std::slice::from_ref(zone));

    let frame = capture.capture_and_encode().unwrap();
    assert!(frame.is_keyframe, "the first frame after the selection is an IDR");
    let mask = runner.health().frame_mask().expect("the frame went through the masker");
    assert!(mask.masks_point(160.0, 75.0) && !mask.masks_point(160.0, 150.0));
    let config = ExecutorConfig {
        display: display(),
        dry_run: true,
        ghost: None,
        force_backend: None,
        privacy: Some(InputPrivacy { provider, max_snapshot_age: staleness_limit(FPS), settle: FOCUS_SETTLE }),
    };
    let executor = DesktopCommandExecutor::new(config, Arc::new(OverlayState::new())).unwrap();
    let click = |x: u32, y: u32| serde_json::json!({ "type": "click", "x": x, "y": y });
    let inside = executor.execute("inside", &serde_json::from_value(click(160, 75)).unwrap()).await;
    assert_eq!(inside.error.as_deref(), Some("blocked_by_privacy_policy:masked_region"), "{inside:?}");
    let outside = executor.execute("outside", &serde_json::from_value(click(160, 150)).unwrap()).await;
    assert!(outside.ok, "{outside:?}");

    harness.press("Undo");
    assert!(runner.load().policy().regions.is_empty(), "a screen drag undoes like a canvas drag");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_screen_drag_follows_the_kind_and_keep_the_toolbar_sets() {
    let mut harness = Harness::before(CliPrivacy::default());
    harness.screen_tools(None);
    harness.press("Spotlight");
    harness.press("Saved");
    harness.select_on_screen(Selection::Drawn(on_screen()));
    let [zone] = harness.regions().try_into().unwrap();
    assert_eq!((zone.kind, zone.scope, zone.display), (RegionKind::Spotlight, RuleScope::Persistent, None));
    let saved = Preferences::load(&harness.path).unwrap().unwrap();
    assert!(saved.profile(&PrivacyProfile::Default).unwrap().regions.iter().any(|region| region.id == zone.id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_or_failed_screen_drag_adds_nothing() {
    let mut harness = Harness::before(CliPrivacy::default());
    harness.screen_tools(None);
    let revision = harness.state().revision();
    harness.select_on_screen(Selection::Cancelled);
    assert!(harness.regions().is_empty() && harness.editor.screen.error.is_none());
    harness.select_on_screen(Selection::Failed("lost the connection to the X server"));
    assert!(harness.regions().is_empty());
    assert_eq!(harness.state().revision(), revision);
    assert!(harness.find("Cannot draw on screen: lost the connection to the X server").is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsupported_desktops_and_ghost_sessions_hide_the_screen_tools_and_say_why() {
    let reason = "KDE Plasma is not a wlroots compositor, so opendyv does not draw mask tools on its screen";
    let mut harness = Harness::before(CliPrivacy::default());
    harness.screen_tools(Some(reason));
    assert!(harness.find("Draw on screen").is_none() && harness.find("Outline zones on screen").is_none());
    assert!(harness.find(&format!("Drawing on screen is off: {reason}")).is_some());
    harness.screen_tools(None);
    assert!(harness.find("Draw on screen").is_some() && harness.find("Outline zones on screen").is_some());
    harness.launcher.ghost = true;
    assert!(harness.find("Draw on screen").is_none() && harness.find("Outline zones on screen").is_none());
    assert!(harness.find(&format!("Drawing on screen is off: {}", screen::GHOST)).is_some());
    harness.editor.screen.outline = true;
    harness.editor.keep_border(&harness.ctx, &mut harness.panel, &harness.cli, harness.launcher);
    assert!(!harness.editor.screen.has_border(), "a ghost session opens no outline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_tools_stay_up_while_the_display_is_read_again() {
    let mut harness = Harness::before(CliPrivacy::default());
    let available = AnnotationCapability::Available { backend: "x11".into() };
    let (_keep, unanswered) = mpsc::channel();
    harness.editor.screen.probe = screen::Probe::Checking(None, unanswered, Some(Ok((display(), available))));
    assert!(harness.find("Draw on screen").is_some(), "the last answer holds until the new one comes");
    let (_keep, unanswered) = mpsc::channel();
    harness.editor.screen.probe = screen::Probe::Checking(None, unanswered, None);
    assert!(harness.find("Draw on screen").is_none());
    assert!(harness.find("Checking whether this desktop can draw on screen…").is_some(), "a first check says so");
}

#[test]
fn ghost_mask_editor_never_probes_host_displays_and_keeps_ghost_prompt() {
    let mut harness = Harness::before(CliPrivacy::default());
    harness.editor.screen.probe = screen::Probe::None;
    harness.launcher.ghost = true;
    let _ = harness.frame(vec![]);
    let _ = harness.frame(vec![]);
    assert!(
        matches!(harness.editor.screen.probe, screen::Probe::None),
        "ghost mask editor must never probe host displays"
    );
    assert!(harness.find("Drag to draw a mask zone over the ghost desktop layout.").is_some());
}
