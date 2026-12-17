use super::*;

const NO_LAYER_SHELL: &str = "the compositor has no wlr-layer-shell (GNOME has none) to draw above other windows";
const CLOSED: &str = "the compositor closed the overlay surface";

fn recorder() -> (OverlayReport, Arc<Mutex<Vec<ScreenOverlay>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    (Arc::new(move |state| sink.lock().unwrap().push(state)), seen)
}

fn never_opened(_: OverlayLost) -> Result<((), &'static str), &'static str> {
    panic!("the session opened a window it must not open")
}

#[test]
fn opted_out_and_ghost_sessions_open_no_window_and_name_where_drawings_show() {
    for (on_desktop, wanted, state) in
        [(true, false, ScreenOverlay::Off), (false, true, ScreenOverlay::Ghost), (false, false, ScreenOverlay::Ghost)]
    {
        let (report, seen) = recorder();
        assert!(screen_overlay(on_desktop, wanted, &report, never_opened).is_none());
        assert_eq!(*seen.lock().unwrap(), [state]);
    }
    assert_eq!(
        ScreenOverlay::Off.line(true, false),
        "Annotations stay off your screen (--no-desktop-overlay); only the shared video shows them"
    );
    assert_eq!(
        ScreenOverlay::Ghost.line(true, true),
        "Annotations stay off your screen (ghost desktop); the shared video and the launcher preview show them"
    );
}

#[test]
fn desktops_without_layer_shell_report_the_fixed_reason_and_never_a_loss() {
    let (report, seen) = recorder();
    let mut lost = None;
    let window = screen_overlay(true, true, &report, |on_lost| {
        lost = Some(on_lost);
        Err::<((), &str), _>(NO_LAYER_SHELL)
    });
    assert!(window.is_none());
    lost.unwrap()(CLOSED);
    assert_eq!(*seen.lock().unwrap(), [ScreenOverlay::Unavailable(NO_LAYER_SHELL)]);
    assert_eq!(
        ScreenOverlay::Unavailable(NO_LAYER_SHELL).line(true, false),
        format!("Annotations stay off your screen ({NO_LAYER_SHELL}); only the shared video shows them")
    );
    assert_eq!(
        ScreenOverlay::Unavailable(NO_LAYER_SHELL).line(false, true),
        format!("Annotations stay off your screen ({NO_LAYER_SHELL}); only the launcher preview shows them")
    );
}

#[test]
fn supported_compositors_report_the_backend_and_a_lost_window_once() {
    let (report, seen) = recorder();
    let mut lost = None;
    let window = screen_overlay(true, true, &report, |on_lost| {
        lost = Some(on_lost);
        Ok(("window", "wlr-layer-shell"))
    });
    assert_eq!(window, Some("window"));
    assert_eq!(*seen.lock().unwrap(), [ScreenOverlay::Active("wlr-layer-shell")]);
    let lost = lost.unwrap();
    thread::spawn(move || lost(CLOSED)).join().unwrap();
    assert_eq!(*seen.lock().unwrap(), [ScreenOverlay::Active("wlr-layer-shell"), ScreenOverlay::Lost(CLOSED)]);
    assert_eq!(
        ScreenOverlay::Active("x11").line(true, false),
        "Opened a window over the shared display for annotations (x11)"
    );
    assert_eq!(
        ScreenOverlay::Lost(CLOSED).line(true, false),
        format!("Annotations stay off your screen (the window closed: {CLOSED}); only the shared video shows them")
    );
}

#[test]
fn a_window_that_closes_while_opening_is_lost_only_after_it_is_active() {
    let (report, seen) = recorder();
    let mut closing = None;
    screen_overlay(true, true, &report, |lost| {
        closing = Some(thread::spawn(move || lost("the X11 compositing manager stopped")));
        thread::sleep(Duration::from_millis(50));
        Ok(((), "x11"))
    });
    closing.unwrap().join().unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        [ScreenOverlay::Active("x11"), ScreenOverlay::Lost("the X11 compositing manager stopped")]
    );
}

#[test]
fn a_window_stuck_past_the_session_keeps_no_observer_alive() {
    let (report, seen) = recorder();
    let mut lost = None;
    screen_overlay(true, true, &report, |on_lost| {
        lost = Some(on_lost);
        Ok(((), "x11"))
    });
    assert_eq!(Arc::strong_count(&report), 1, "the window holds the session's observer");
    drop(report);
    lost.unwrap()(CLOSED);
    assert_eq!(*seen.lock().unwrap(), [ScreenOverlay::Active("x11")]);
}

#[test]
fn each_overlay_state_logs_one_line_and_reaches_the_observer_once() {
    let (_guard, logs) = capture_logs();
    let (tx, rx) = std::sync::mpsc::channel();
    let observe: Observer = Arc::new(move |event| tx.send(event).unwrap());
    let report: OverlayReport = Arc::new(move |state| report_screen_overlay(state, true, true, Some(&observe)));
    let mut lost = None;
    screen_overlay(true, true, &report, |on_lost| {
        lost = Some(on_lost);
        Ok(((), "x11"))
    });
    lost.unwrap()(CLOSED);

    let logs = logs();
    assert_eq!(logs.lines().count(), 2, "{logs}");
    assert!(logs.lines().next().unwrap().contains(" INFO ") && logs.contains("for annotations (x11)"));
    let lost_line = ScreenOverlay::Lost(CLOSED).line(true, true);
    assert!(lost_line.ends_with("the shared video and the launcher preview show them"));
    assert!(logs.lines().nth(1).is_some_and(|line| line.contains(" WARN ") && line.ends_with(&lost_line)), "{logs}");
    let events: Vec<_> = rx.try_iter().collect();
    assert!(
        matches!(
            events.as_slice(),
            [
                SessionEvent::ScreenOverlay { state: ScreenOverlay::Active("x11"), .. },
                SessionEvent::ScreenOverlay { state: ScreenOverlay::Lost(CLOSED), line },
            ] if *line == lost_line
        ),
        "{events:?}"
    );
}
