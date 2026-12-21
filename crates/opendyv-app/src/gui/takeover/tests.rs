use super::*;
use egui::{Rect, pos2, vec2};

fn button(pos: Pos2, pressed: bool) -> Event {
    Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE }
}

fn wheel(unit: MouseWheelUnit, delta: Vec2) -> Event {
    Event::MouseWheel {
        unit,
        delta,
        modifiers: Modifiers::NONE,
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
    }
}

#[test]
fn letterbox_ignores_presses_but_releases_a_drag_and_accumulates_trackpad_motion() {
    let canvas = Rect::from_min_size(pos2(40., 60.), vec2(240., 150.));
    let target = GhostPreviewTarget { canvas, display: vec2(640., 400.) };
    let mut held = Held::default();
    let outside = pos2(20., 100.);
    let mut sent = vec![];
    for event in [
        button(outside, true),
        wheel(MouseWheelUnit::Line, vec2(1., 0.)),
        button(outside, false),
        button(canvas.max, true),
        button(outside, false),
        Event::PointerMoved(canvas.center()),
        wheel(MouseWheelUnit::Point, vec2(16., -16.)),
        wheel(MouseWheelUnit::Point, vec2(16., -16.)),
    ] {
        held.translate(event, target, &mut sent);
    }
    assert!(matches!(
        sent.as_slice(),
        [
            Input::Pointer(639, 399, PointerAction::Press("left")),
            Input::Release("left"),
            Input::Pointer(320, 200, PointerAction::Move),
            Input::Pointer(320, 200, PointerAction::Scroll(-1, 1))
        ]
    ));
}

#[test]
fn physical_keys_keep_modifiers_separate_and_never_paste_host_text() {
    let mut held = Held::default();
    let target = GhostPreviewTarget { canvas: Rect::EVERYTHING, display: Vec2::ZERO };
    let mut sent = vec![];
    let key = |pressed, repeat| Event::Key {
        key: Key::Q,
        physical_key: Some(Key::A),
        modifiers: Modifiers::SHIFT,
        pressed,
        repeat,
    };
    for event in [
        key(true, false),
        key(true, true),
        Event::Text("Q".into()),
        Event::Paste("private".into()),
        key(false, false),
        Event::ModifiersChanged(Modifiers::NONE),
    ] {
        held.translate(event, target, &mut sent);
    }
    assert!(matches!(
        sent.as_slice(),
        [Input::Key("shift", true), Input::Key("A", true), Input::Key("A", false), Input::Key("shift", false)]
    ));
}

#[test]
fn linux_physical_keys_preserve_super_until_both_sides_release() {
    let mut held = Held::default();
    let target = GhostPreviewTarget { canvas: Rect::EVERYTHING, display: Vec2::ZERO };
    let mut sent = vec![];
    for (key, pressed) in [
        (Key::SuperLeft, true),
        (Key::SuperRight, true),
        (Key::SuperLeft, false),
        (Key::A, true),
        (Key::A, false),
        (Key::SuperRight, false),
        (Key::CapsLock, true),
        (Key::CapsLock, false),
        (Key::PrintScreen, true),
        (Key::PrintScreen, false),
        (Key::Menu, true),
        (Key::Menu, false),
    ] {
        let event = Event::Key { key, physical_key: Some(key), modifiers: Modifiers::NONE, pressed, repeat: false };
        held.translate(event, target, &mut sent);
    }
    assert!(matches!(
        sent.as_slice(),
        [
            Input::Key("super", true),
            Input::Key("A", true),
            Input::Key("A", false),
            Input::Key("super", false),
            Input::Key("CapsLock", true),
            Input::Key("CapsLock", false),
            Input::Key("PrintScreen", true),
            Input::Key("PrintScreen", false),
            Input::Key("Menu", true),
            Input::Key("Menu", false)
        ]
    ));
}

#[cfg(target_os = "linux")]
mod live {
    use super::*;
    use crate::gui::OpenDyvGui;
    use crate::gui::session::Session;
    use crate::runner::RunOptions;
    use clap::Parser;
    use egui::{Context, FullOutput, Shape};
    use opendyv_auth::{AuthSource, Credentials};
    use opendyv_lab::mock::{MockConfig, MockPeer, MockServer, PeerAction};
    use opendyv_platform::{GhostDesktop, ReadinessStatus, ghost::bridge::user_input_tests::receive_on};
    use opendyv_protocol::{CommandUpdate, parse_dsl_line};
    use serde_json::json;
    use std::{sync::Arc, time::Duration};
    use tokio::time::timeout;

    const WAIT: Duration = Duration::from_secs(15);

    struct Launcher {
        ctx: Context,
        app: OpenDyvGui,
    }

    impl Launcher {
        fn frame(&mut self, events: Vec<Event>) -> FullOutput {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(640., 600.))),
                events,
                ..Default::default()
            };
            let mut output = self.ctx.run_ui(input, |ui| {
                self.app.curtain_shortcut(ui.ctx());
                self.app.session.poll(ui.ctx());
                self.app.controls(ui);
                self.app.preview(ui);
            });
            output.textures_delta.clear();
            output
        }

        fn click(&mut self, label: &str) {
            let frame = self.frame(vec![]);
            let pos = frame
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    Shape::Text(t) if t.galley.text() == label => Some(t.visual_bounding_rect().center()),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {label}"));
            for pressed in [true, false] {
                self.frame(vec![Event::PointerMoved(pos), button(pos, pressed)]);
            }
        }

        async fn wait(&mut self, ready: impl Fn(&Mode) -> bool) {
            let control = &mut self.app.session.takeover().unwrap().control;
            timeout(WAIT, control.mode.wait_for(ready)).await.unwrap().unwrap();
        }

        async fn wait_for_preview(&mut self) {
            timeout(WAIT, async {
                loop {
                    self.frame(vec![]);
                    if self.app.session.can_drive() && self.app.video.is_some() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }

        fn canvas(&mut self) -> Rect {
            let frame = self.frame(vec![]);
            let texture = self.app.video.as_ref().unwrap().texture.id();
            frame
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    Shape::Mesh(mesh) if mesh.texture_id == texture => Some(mesh.calc_bounds()),
                    _ => None,
                })
                .unwrap()
        }

        fn hold(&mut self) {
            let pos = self.canvas().lerp_inside(vec2(0.251, 0.751));
            self.frame(vec![
                Event::PointerMoved(pos),
                wheel(MouseWheelUnit::Line, vec2(0., 1.)),
                Event::PointerButton {
                    pos,
                    button: PointerButton::Secondary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
                Event::Key {
                    key: Key::A,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                },
                Event::Text("a".into()),
            ]);
            assert!(self.app.prompt.is_empty());
        }
    }

    async fn agent(peer: &MockPeer, seq: u64, dsl: &str) -> serde_json::Value {
        let cmd: CommandUpdate = serde_json::from_value(json!({
            "op":"ready", "id":format!("cmd-{seq}"), "command":parse_dsl_line(dsl).unwrap()
        }))
        .unwrap();
        peer.act(vec![PeerAction::commands(seq, vec![cmd])]).await.unwrap();
        let log = peer.wait_until(WAIT, |o| o.command_result_messages.len() >= seq as usize).await.unwrap();
        let message: serde_json::Value =
            serde_json::from_slice(&log.command_result_messages[seq as usize - 1]).unwrap();
        message["results"][0].clone()
    }

    async fn connect(ghost: &GhostDesktop, flags: &[&str]) -> (Launcher, MockPeer, MockServer) {
        let peer = MockPeer::new();
        let server =
            MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();
        let crate::Commands::Gui(args) = crate::Cli::try_parse_from(
            ["opendyv", "gui", "--ghost", "--no-audio", "--no-ice-servers", "--signaling-url", &server.signaling_url()]
                .into_iter()
                .chain(flags.iter().copied()),
        )
        .unwrap()
        .command
        else {
            unreachable!()
        };
        let mut options: RunOptions = args.into();
        options.ghost.as_mut().unwrap().attached = Some(ghost.target().clone());
        let (ctx, mut app) = crate::gui::tests::launcher();
        app.session = Session::new(options);
        app.session
            .submit(&ctx, Some("inspect"), async {
                Ok(Credentials { access_token: "synthetic".into(), account_id: None, source: AuthSource::EnvVar })
            })
            .unwrap();
        peer.wait_for_received(1, WAIT).await.unwrap();
        let mut ui = Launcher { ctx, app };
        ui.wait_for_preview().await;
        (ui, peer, server)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn takeover_skips_masked_pointer_actions_but_releases_a_drag() {
        if opendyv_platform::probe_ghost_readiness().check.status != ReadinessStatus::Ready {
            return;
        }
        let ghost = GhostDesktop::start(640, 400, false).unwrap();
        let (mut queue, mut events) = receive_on(ghost.target());
        let (mut ui, peer, server) =
            connect(&ghost, &["--spotlight", "0,0,0.5,1", "--mask-region", "0,0,0.5,0.5", "--max-width", "320"]).await;
        let mask = ui.app.session.preferences.live_session().unwrap().provider.health().frame_mask().unwrap();
        assert_eq!(mask.mask.size(), (320, 200));
        assert!(!mask.masks_point(160., 300.));
        assert!(mask.masks_point(480., 300.) && mask.masks_point(160., 100.));
        ui.click("Take over");
        ui.wait(|mode| matches!(mode, Mode::Driving(_))).await;
        let canvas = ui.canvas();
        let visible = canvas.lerp_inside(vec2(0.251, 0.751));
        for hidden in [canvas.lerp_inside(vec2(0.75, 0.75)), canvas.lerp_inside(vec2(0.25, 0.25))] {
            ui.frame(vec![Event::PointerMoved(visible), button(visible, true)]);
            ui.frame(vec![
                Event::PointerMoved(hidden),
                button(hidden, false),
                button(hidden, true),
                button(hidden, false),
                wheel(MouseWheelUnit::Line, vec2(0., 1.)),
            ]);
            ui.frame(
                [true, false]
                    .map(|pressed| Event::Key {
                        key: Key::B,
                        physical_key: Some(Key::B),
                        pressed,
                        repeat: false,
                        modifiers: Modifiers::NONE,
                    })
                    .to_vec(),
            );
            timeout(WAIT, async {
                loop {
                    queue.roundtrip(&mut events).unwrap();
                    if events.keys.last() == Some(&(48, false)) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(events.position, Some((160., 300.)));
            assert_eq!(events.buttons, [(0x110, true), (0x110, false)]);
            assert!(events.scroll.is_empty());
            events.keys.clear();
            events.buttons.clear();
        }
        drop(ui);
        peer.shutdown().await;
        server.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ghost_launcher_takes_over_releases_holds_and_hands_back() {
        if opendyv_platform::probe_ghost_readiness().check.status != ReadinessStatus::Ready {
            return;
        }
        let ghost = GhostDesktop::start(640, 400, false).unwrap();
        let (mut queue, mut events) = receive_on(ghost.target());
        let (mut ui, peer, server) = connect(&ghost, &[]).await;
        assert!(!ui.app.session.taken_over());
        ui.click("Pick window");
        assert!(ui.app.session.app_picker.is_ghost_preview_picking());
        ui.click("Take over");
        assert!(!ui.app.session.taken_over());
        ui.click("Cancel pick");
        assert!(!ui.app.session.app_picker.is_picking());
        assert_eq!(agent(&peer, 1, "hold shift").await["status"], "succeeded");
        ui.click("Take over");
        ui.wait(|mode| matches!(mode, Mode::Driving(_))).await;
        assert_eq!(agent(&peer, 2, "press b").await["code"], "input_failed");
        for step in ["blur", "curtain", "lens", "hand back", "disconnect"] {
            ui.hold();
            timeout(WAIT, async {
                loop {
                    queue.roundtrip(&mut events).unwrap();
                    if events.keys.last() == Some(&(30, true)) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("missing key before {step}: {:?}, {:?}", events.keys, events.buttons));
            if step == "blur" {
                assert_eq!(events.keys, [(42, true), (42, false), (30, true)]);
            }
            assert_eq!(events.position, Some((160., 300.)));
            assert_eq!(events.buttons, [(0x111, true)]);
            assert_eq!(events.scroll.len(), 1);
            assert_eq!(events.scroll[0].1, -1);
            match step {
                "blur" => {
                    ui.frame(vec![Event::WindowFocused(false)]);
                }
                "curtain" => ui.app.session.set_curtain(true),
                "lens" => {
                    let live = ui.app.session.preferences.live_session().unwrap();
                    let _transition = live.provider.lens().begin_transition();
                    ui.frame(vec![]);
                    assert!(!ui.app.session.can_drive());
                }
                "hand back" => ui.click("Hand back"),
                "disconnect" => peer.act(vec![PeerAction::Disconnect]).await.unwrap(),
                _ => unreachable!(),
            }
            timeout(WAIT, async {
                loop {
                    queue.roundtrip(&mut events).unwrap();
                    if events.keys.last() == Some(&(30, false)) && events.buttons.last() == Some(&(0x111, false)) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            ui.frame(vec![
                Event::Key {
                    key: Key::A,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                },
                Event::PointerButton {
                    pos: Pos2::ZERO,
                    button: PointerButton::Secondary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ]);
            events.keys.clear();
            events.buttons.clear();
            events.scroll.clear();
            match step {
                "blur" | "curtain" | "lens" => {
                    ui.wait(|mode| matches!(mode, Mode::Paused)).await;
                    if step == "blur" {
                        assert_eq!(agent(&peer, 3, "press b").await["code"], "input_failed");
                    } else if step == "curtain" {
                        ui.app.session.set_curtain(false);
                    }
                    ui.wait_for_preview().await;
                    ui.click("Resume control");
                }
                "hand back" => {
                    ui.wait(|mode| matches!(mode, Mode::Watching)).await;
                    assert_eq!(agent(&peer, 4, "move 10,20").await["status"], "succeeded");
                    ui.click("Take over");
                }
                _ => break,
            }
            ui.wait(|mode| matches!(mode, Mode::Driving(_))).await;
        }
        drop(ui);
        peer.shutdown().await;
        server.shutdown().await;
    }
}
