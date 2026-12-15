//! Real input regression tests. Run as an unprivileged user with the published
//! pf binaries and the tools listed in README.md. The child test never uses
//! the caller's display or session bus.
#![cfg(target_os = "linux")]

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use opendyv_lab::mock::{MockConfig, MockPeer, MockServer, PeerAction};
use opendyv_platform::{
    DesktopCommandExecutor, DisplayInfo, ExecutorConfig, InputBackendKind, OverlayState, list_displays_detailed,
};
use opendyv_protocol::{ClientEvent, CommandBody, CommandUpdate, CommandUpdateOp, parse_dsl_line};

struct Desktop {
    dir: PathBuf,
    children: Vec<Child>,
    environment: Vec<(&'static str, String)>,
}

impl Desktop {
    fn new(suite: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("opendyv-input-{}-{suite}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        Self { dir, children: Vec::new(), environment: vec![("LANG", "C.UTF-8".into())] }
    }

    fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &self.dir)
            .env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
            .envs(self.environment.iter().map(|(name, value)| (*name, value)));
        command
    }

    fn start(&mut self, name: &str, mut command: Command) {
        let log = File::create(self.dir.join(name)).unwrap();
        self.children.push(command.stdin(Stdio::null()).stdout(log.try_clone().unwrap()).stderr(log).spawn().unwrap());
    }

    fn x11(&mut self) {
        // Authentication is established before Xvfb starts, including on its
        // local socket. Never fall back to the caller's X server.
        let number = (216..512)
            .find(|n| {
                !Path::new(&format!("/tmp/.X{n}-lock")).exists() && !Path::new(&format!("/tmp/.X11-unix/X{n}")).exists()
            })
            .expect("no free isolated X display");
        let display = format!(":{number}");
        let auth = self.dir.join("Xauthority");
        File::create(&auth).unwrap();
        let mut random = [0; 16];
        File::open("/dev/urandom").unwrap().read_exact(&mut random).unwrap();
        let cookie: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        assert!(
            self.command("xauth")
                .arg("-f")
                .arg(&auth)
                .args(["add", &display, "MIT-MAGIC-COOKIE-1", &cookie])
                .status()
                .unwrap()
                .success()
        );
        let mut server = self.command("Xvfb");
        server.args([&display, "-screen", "0", "960x720x24", "-nolisten", "tcp", "-auth"]).arg(&auth);
        self.start("xvfb.log", server);
        self.environment.extend([
            ("DISPLAY", display),
            ("XAUTHORITY", auth.to_str().unwrap().into()),
            ("XDG_SESSION_TYPE", "x11".into()),
        ]);
        wait_for(|| self.command("xdpyinfo").output().unwrap().status.success());
        let mut recorder = self.command("xev");
        recorder.args(["-geometry", "960x720+0+0"]);
        self.start("xevents", recorder);
        let window = wait_value(|| {
            let result = self.command("xdotool").args(["search", "--name", "^Event Tester$"]).output().unwrap();
            result.status.success().then(|| String::from_utf8(result.stdout).unwrap())
        });
        assert!(self.command("xdotool").args(["windowfocus", window.trim()]).status().unwrap().success());
    }

    fn sway(&mut self, outputs: &str, scale: &str) {
        let config = self.dir.join("sway.conf");
        fs::write(&config, format!(
            "xwayland disable\nseat seat0 fallback true\noutput HEADLESS-1 mode 960x720 scale {scale}\nfor_window [app_id=\"wev\"] fullscreen enable\n"
        )).unwrap();
        self.environment.extend([
            ("XDG_RUNTIME_DIR", self.dir.to_str().unwrap().into()),
            ("WLR_BACKENDS", "headless".into()),
            ("WLR_HEADLESS_OUTPUTS", outputs.into()),
            ("WLR_LIBINPUT_NO_DEVICES", "1".into()),
            ("WLR_RENDERER", "pixman".into()),
        ]);
        let mut server = self.command("sway");
        server.args(["--unsupported-gpu", "-c"]).arg(config);
        self.start("compositor.log", server);
        let socket = wait_value(|| {
            fs::read_dir(&self.dir).unwrap().flatten().find_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                (name.starts_with("sway-ipc.") && name.ends_with(".sock")).then_some(entry.path())
            })
        });
        self.environment.extend([("WAYLAND_DISPLAY", "wayland-1".into()), ("XDG_SESSION_TYPE", "wayland".into())]);
        // GNU stdbuf uses exec; the wrapper and observer share one process.
        let mut recorder = self.command("stdbuf");
        recorder.args(["-oL", "-eL", "wev"]);
        self.start("events", recorder);
        wait_for(|| {
            let result = self.command("swaymsg").arg("-s").arg(&socket).args(["-t", "get_tree"]).output().unwrap();
            result.status.success() && String::from_utf8_lossy(&result.stdout).contains("\"name\": \"wev\"")
        });
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        for child in self.children.iter_mut().rev() {
            if matches!(child.try_wait(), Ok(None)) {
                // SAFETY: the child is live and owned by this fixture.
                unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
                let deadline = Instant::now() + Duration::from_secs(2);
                while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let _ = child.kill();
            }
            let _ = child.wait();
        }
        if std::thread::panicking() {
            eprintln!("Native test logs: {}", self.dir.display());
        } else {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

fn wait_value<T>(mut ready: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        if let Some(value) = ready() {
            return value;
        }
        assert!(Instant::now() < deadline, "native fixture or expected event did not arrive");
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn wait_for(mut ready: impl FnMut() -> bool) {
    wait_value(|| ready().then_some(()));
}

#[test]
#[ignore = "requires released pf binaries, Xvfb, Sway and event observers"]
fn published_perfuncted() {
    let stable = std::env::var_os("OPENDYV_TEST_PF_230").expect("set OPENDYV_TEST_PF_230");
    let modern = std::env::var_os("OPENDYV_TEST_PF_231").expect("set OPENDYV_TEST_PF_231");
    for (suite, pf) in [
        ("x11-230", &stable),
        ("x11-231", &modern),
        ("wayland-230", &stable),
        ("wayland-231", &modern),
        ("wayland-scale", &modern),
        ("wayland-multi", &modern),
    ] {
        let mut desktop = Desktop::new(suite);
        let x11 = suite.starts_with("x11-");
        let mixed = matches!(suite, "wayland-230" | "wayland-231");
        if x11 || mixed {
            desktop.x11();
        }
        if !x11 {
            desktop.sway(
                if suite == "wayland-multi" { "2" } else { "1" },
                if suite == "wayland-scale" { "1.5" } else { "1" },
            );
        }
        let pf = fs::canonicalize(pf).unwrap();
        let path = std::env::join_paths(
            std::iter::once(pf.parent().unwrap().to_owned())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        assert_eq!(pf.file_name().unwrap(), "pf");
        let xevents = desktop.dir.join("xevents");
        let x11_offset = mixed.then(|| fs::metadata(&xevents).unwrap().len() as usize);
        let result = desktop
            .command(std::env::current_exe().unwrap())
            .args(["--exact", "native_child", "--ignored", "--nocapture"])
            .env("PATH", &path)
            .env("OPENDYV_NATIVE_SUITE", suite)
            .env("OPENDYV_NATIVE_EVENTS", desktop.dir.join(if x11 { "xevents" } else { "events" }))
            .env("PF_FORCE_INPUT", "uinput")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{suite}: {}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        if matches!(suite, "x11-231" | "wayland-231") {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(run_session_regression(&desktop, &path, x11));
        }
        if let Some(start) = x11_offset {
            check_events(&xevents, start, &[]);
        }
        eprintln!("{suite}: native input assertions passed");
    }
}

async fn run_session_regression(desktop: &Desktop, path: &OsStr, x11: bool) {
    let wait = Duration::from_secs(8);
    let peer = MockPeer::with_open_script(Vec::new());
    let config = MockConfig { answerer: Arc::new(peer.clone()), ..MockConfig::default() };
    let server = MockServer::start(config).await.unwrap();
    let mut cli = desktop.command(env!("CARGO_BIN_EXE_opendyv"));
    let runner_log = desktop.dir.join("runner.log");
    cli.args([
        "run",
        "--no-video",
        "--no-ice-servers",
        "--signaling-url",
        &server.signaling_url(),
        "native regression",
    ])
    .env("PATH", path)
    .env("OPENDYV_INPUT_BACKEND", "perfuncted")
    .env("OPENDYV_ACCESS_TOKEN", "synthetic-test-token")
    .env("OPENDYV_ACCOUNT_ID", "synthetic-test-account")
    .stdin(Stdio::null())
    .stdout(File::create(&runner_log).unwrap())
    .stderr(File::create(desktop.dir.join("runner.err")).unwrap());
    let mut child = tokio::process::Command::from(cli).kill_on_drop(true).spawn().unwrap();
    // Sending before both negotiated channels open can race local SCTP stream creation.
    peer.wait_until(wait, |state| state.channel_opened).await.unwrap();
    tokio::task::spawn_blocking(move || {
        wait_for(|| fs::read_to_string(&runner_log).unwrap().contains("Skydive WebRTC DataChannel (id=0) opened"));
    })
    .await
    .unwrap();
    peer.act(vec![PeerAction::SessionCreated]).await.unwrap();
    peer.wait_for_received(1, wait).await.unwrap();
    let events = desktop.dir.join(if x11 { "xevents" } else { "events" });
    let offset = || fs::metadata(&events).unwrap().len() as usize;
    let ready = |id, dsl| runner_update(id, Some(dsl));

    let start = offset();
    if x11 {
        peer.act(vec![PeerAction::commands(1, vec![ready("hold", "hold ctrl"), ready("press", "press w")])])
            .await
            .unwrap();
        check_results(&peer, 2, 1, &[("hold", false), ("press", false)]).await;
        check_events(&events, start, &[]);
    } else {
        peer.act(vec![PeerAction::commands(
            1,
            vec![ready("hold", "hold shift"), ready("pause", "sleep 5000"), ready("click", "click 200,200")],
        )])
        .await
        .unwrap();
        check_runner_shift(&events, start, false).await;
        peer.act(vec![PeerAction::commands(2, vec![runner_update("click", None)])]).await.unwrap();
        check_results(&peer, 2, 1, &[("hold", true), ("pause", false), ("click", false)]).await;
        check_runner_shift(&events, start, true).await;

        let start = offset();
        peer.act(vec![PeerAction::commands(
            3,
            vec![ready("hold", "hold shift"), ready("pause", "sleep 5000"), ready("click", "click 200,200")],
        )])
        .await
        .unwrap();
        check_runner_shift(&events, start, false).await;
        peer.act(vec![PeerAction::commands(4, vec![ready("remote-stop", "stop"), ready("rehold", "hold ctrl")])])
            .await
            .unwrap();
        check_results(&peer, 3, 3, &[("hold", true), ("pause", false), ("click", false)]).await;
        check_results(&peer, 4, 4, &[("remote-stop", true), ("rehold", false)]).await;
        check_runner_shift(&events, start, true).await;

        let start = offset();
        peer.act(vec![PeerAction::commands(
            5,
            vec![ready("hold", "hold shift"), ready("stop", "stop"), ready("rehold", "hold ctrl")],
        )])
        .await
        .unwrap();
        check_results(&peer, 5, 5, &[("hold", true), ("stop", true), ("rehold", false)]).await;
        check_runner_shift(&events, start, true).await;

        let start = offset();
        peer.act(vec![PeerAction::commands(6, vec![ready("hold", "hold shift")])]).await.unwrap();
        check_results(&peer, 6, 6, &[("hold", true)]).await;
        check_runner_shift(&events, start, false).await;
        peer.act(vec![PeerAction::Disconnect]).await.unwrap();
        assert!(
            tokio::time::timeout(wait, child.wait())
                .await
                .expect("runner did not exit after transport loss")
                .unwrap()
                .success()
        );
        check_runner_shift(&events, start, true).await;
        peer.shutdown().await;
        server.shutdown().await;
        return;
    }
    peer.act(vec![PeerAction::Disconnect]).await.unwrap();
    assert!(tokio::time::timeout(wait, child.wait()).await.unwrap().unwrap().success());
    peer.shutdown().await;
    server.shutdown().await;
}

async fn check_runner_shift(path: &Path, offset: usize, released: bool) {
    let expected: &[&str] = if released { &["key down", "key up"] } else { &["key down"] };
    let event_log = path.to_path_buf();
    tokio::task::spawn_blocking(move || check_events(&event_log, offset, expected)).await.unwrap();
    let trace = fs::read_to_string(path).unwrap();
    assert_eq!(trace[offset..].matches("sym: Shift_L").count(), expected.len());
}

fn runner_update(id: &str, dsl: Option<&str>) -> CommandUpdate {
    CommandUpdate {
        op: if dsl.is_some() { CommandUpdateOp::Ready } else { CommandUpdateOp::Cancelled },
        id: id.into(),
        input_video_capture_ntp_ms: None,
        command: dsl.map(|dsl| parse_dsl_line(dsl).unwrap()),
        preview: None,
        append: None,
        field: None,
        command_type: None,
    }
}

async fn check_results(peer: &MockPeer, index: usize, seq: u64, expected: &[(&str, bool)]) {
    let event = peer.wait_for_received(index, Duration::from_secs(3)).await.unwrap();
    let ClientEvent::ComputerCommandResults { batch_seq, results } = event else {
        panic!("expected command results, got {event:?}");
    };
    assert_eq!(batch_seq, Some(seq));
    let actual: Vec<_> = results.iter().map(|result| (result.command_id.as_str(), result.ok)).collect();
    assert_eq!(actual, expected, "{results:?}");
}

fn executor(dry_run: bool, wayland: bool) -> DesktopCommandExecutor {
    executor_on(dry_run, if wayland { wayland_fixture() } else { x11_output() })
}

fn wayland_fixture() -> DisplayInfo {
    DisplayInfo { id: 1, name: "fixture".into(), x: 0, y: 0, width: 0, height: 0, scale_factor: 1.0, is_primary: true }
}

fn x11_output() -> DisplayInfo {
    let output = list_displays_detailed().unwrap().primary_for_input().unwrap();
    assert_eq!((output.x, output.y, output.width, output.height), (0, 0, 960, 720));
    output
}

fn executor_on(dry_run: bool, display: DisplayInfo) -> DesktopCommandExecutor {
    DesktopCommandExecutor::new(
        ExecutorConfig { dry_run, display, force_backend: Some(InputBackendKind::LinuxPerfuncted) },
        Arc::new(OverlayState::new()),
    )
    .unwrap()
}

fn recorded(path: &Path, offset: usize) -> Vec<String> {
    let log = fs::read_to_string(path).unwrap();
    let mut events = Vec::new();
    let mut x11_label = "";
    for line in log[offset..].lines() {
        if line.contains("wl_pointer") || line.contains("wl_keyboard") {
            if let Some((_, motion)) = line.split_once("x, y: ") {
                if line.contains("] motion:") {
                    let (x, y) = motion.split_once(", ").unwrap();
                    let point =
                        format!("move {},{}", x.parse::<f64>().unwrap().round(), y.parse::<f64>().unwrap().round());
                    if events.last() != Some(&point) {
                        events.push(point);
                    }
                }
            } else if let Some((_, button)) = line.split_once("; button: ") {
                let name = button.split_whitespace().nth(1).unwrap().trim_matches(['(', ')', ',']);
                let event = format!("button {name} {}", if line.contains("state: 1") { "down" } else { "up" });
                if events.last() != Some(&event) {
                    events.push(event);
                }
            } else if line.contains("] key: serial:") {
                events.push(if line.contains("state: 1") { "key down".into() } else { "key up".into() });
            } else if line.contains("] axis: time:") {
                let axis = if line.contains("(horizontal)") { "horizontal" } else { "vertical" };
                let value = line.split_once("value: ").unwrap().1.parse::<f64>().unwrap();
                let event = format!("scroll {axis} {}", value.signum());
                if events.last() != Some(&event) {
                    events.push(event);
                }
            }
        } else if ["MotionNotify", "ButtonPress", "ButtonRelease", "KeyPress", "KeyRelease"]
            .iter()
            .any(|name| line.starts_with(name))
        {
            x11_label = line.split_whitespace().next().unwrap();
            if x11_label == "KeyPress" {
                events.push("key down".into());
            }
            if x11_label == "KeyRelease" {
                events.push("key up".into());
            }
        } else if x11_label == "MotionNotify" {
            if let Some((_, point)) = line.split_once("root:(") {
                events.push(format!("move {}", point.split_once(')').unwrap().0));
            }
        } else if x11_label.starts_with("Button")
            && let Some((_, suffix)) = line.split_once(", button ")
        {
            let button = suffix.split(',').next().unwrap();
            let state = if x11_label == "ButtonPress" { "down" } else { "up" };
            let button = match button {
                "1" => "left",
                "2" => "middle",
                "3" => "right",
                other => other,
            };
            events.push(format!("button {button} {state}"));
        }
    }
    events
}

async fn execute(live: &DesktopCommandExecutor, cmd: &CommandBody, accepted: bool) {
    let result = live.execute("native", cmd).await;
    assert_eq!(result.ok, accepted, "{cmd:?}: {:?}", result.error);
}

fn check_events(path: &Path, offset: usize, expected: &[&str]) {
    if !expected.is_empty() {
        let deadline = Instant::now() + Duration::from_secs(3);
        while recorded(path, offset).len() < expected.len() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(15));
        }
    }
    // Detect trailing events, including startup keys or a second release.
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(recorded(path, offset), expected);
}

#[tokio::test]
#[ignore = "child of published_perfuncted"]
async fn native_child() {
    let suite = std::env::var("OPENDYV_NATIVE_SUITE").expect("run the published_perfuncted test");
    let path = PathBuf::from(std::env::var_os("OPENDYV_NATIVE_EVENTS").unwrap());
    let wayland = suite.starts_with("wayland-");
    let live = executor(false, wayland);
    let preview = executor(true, wayland);
    let offset = || fs::metadata(&path).unwrap().len() as usize;
    let start = offset();
    let movement = parse_dsl_line("move 200,200").unwrap();
    execute(&preview, &movement, true).await;
    check_events(&path, start, &[]);
    if !matches!(suite.as_str(), "x11-230" | "x11-231" | "wayland-231") {
        execute(&live, &movement, false).await;
        check_events(&path, start, &[]);
        return;
    }
    execute(&live, &movement, true).await;
    check_events(&path, start, &["move 200,200"]);

    let mut relative = movement;
    relative.relative = Some(true);
    relative.x = Some(-20.0);
    relative.y = Some(30.0);
    let start = offset();
    execute(&live, &relative, true).await;
    check_events(&path, start, &["move 180,230"]);

    let start = offset();
    execute(&live, &parse_dsl_line("move 1,1").unwrap(), true).await;
    check_events(&path, start, &["move 959,719"]);
    let start = offset();
    execute(&live, &parse_dsl_line("move 180,230").unwrap(), true).await;
    check_events(&path, start, &["move 180,230"]);

    let modern = suite != "x11-230";
    let start = offset();
    let click = serde_json::from_str(r#"{"type":"click","button":"middle","action":"double"}"#).unwrap();
    execute(&live, &click, modern).await;
    check_events(
        &path,
        start,
        if modern {
            &["button middle down", "button middle up", "button middle down", "button middle up"]
        } else {
            &[]
        },
    );

    for (button, modern_required) in [("left", false), ("middle", true), ("right", true)] {
        let start = offset();
        let command = serde_json::from_value(serde_json::json!({
            "type": "drag", "button": button, "from": {"x": 290, "y": 300}, "to": {"x": 320, "y": 340}
        }))
        .unwrap();
        execute(&live, &command, modern || !modern_required).await;
        if modern || !modern_required {
            let down = format!("button {button} down");
            let up = format!("button {button} up");
            check_events(&path, start, &["move 290,300", &down, "move 320,340", &up]);
        } else {
            check_events(&path, start, &[]);
        }
    }
    let start = offset();
    execute(&live, &parse_dsl_line("text ab").unwrap(), true).await;
    check_events(&path, start, &["key down", "key up", "key down", "key up"]);
    let start = offset();
    execute(&live, &parse_dsl_line("press delete").unwrap(), true).await;
    check_events(&path, start, &["key down", "key up"]);
    let start = offset();
    execute(&live, &parse_dsl_line("hotkey ctrl+a").unwrap(), true).await;
    if wayland {
        check_events(&path, start, &["key down", "key up"]);
        let trace = fs::read_to_string(&path).unwrap();
        let trace = &trace[start..];
        let control = trace.find("00000004: Control").unwrap();
        let pressed = trace.find("state: 1 (pressed)").unwrap();
        let released = trace.find("state: 0 (released)").unwrap();
        let cleared = trace.rfind("depressed: 00000000").unwrap();
        assert!(control < pressed && pressed < released && released < cleared);
        assert!(trace.contains("sym: a "));
    } else {
        check_events(&path, start, &["key down", "key down", "key up", "key up"]);
    }
    let start = offset();
    let scroll = serde_json::from_str(r#"{"type":"scroll","dx":-2,"dy":1}"#).unwrap();
    execute(&live, &scroll, !wayland).await;
    check_events(
        &path,
        start,
        if wayland {
            &[]
        } else {
            &["button 5 down", "button 5 up", "button 6 down", "button 6 up", "button 6 down", "button 6 up"]
        },
    );
    if !wayland {
        let start = offset();
        // The pointer is beyond this selected capture rectangle. A scroll
        // must not reach even the focused event window in that situation.
        let restricted = executor_on(false, DisplayInfo { width: 300, height: 300, ..x11_output() });
        let result = restricted.execute("wrong-output-scroll", &scroll).await;
        assert!(!result.ok && result.error.unwrap().contains("pf output does not match the selected OpenDyv display"));
        check_events(&path, start, &[]);

        let live_output = x11_output();
        let stale = [
            ("moved", DisplayInfo { x: 40, ..live_output.clone() }, "moved"),
            (
                "missing",
                DisplayInfo { id: live_output.id.wrapping_add(1), name: "missing".into(), ..live_output.clone() },
                "no longer present",
            ),
            (
                "replaced",
                DisplayInfo { id: live_output.id.wrapping_add(1), ..live_output.clone() },
                "no longer present",
            ),
        ];
        let gestures = [
            "move 200,200",
            r#"{"type":"move","x":-20,"y":30,"relative":true}"#,
            r#"{"type":"click","x":300,"y":300}"#,
            r#"{"type":"drag","from":{"x":290,"y":300},"to":{"x":320,"y":340}}"#,
        ];
        let start = offset();
        for (change, selected, reason) in stale {
            let stale_executor = executor_on(false, selected);
            for gesture in gestures {
                let cmd = match gesture.strip_prefix('{') {
                    Some(_) => serde_json::from_str(gesture).unwrap(),
                    None => parse_dsl_line(gesture).unwrap(),
                };
                let result = stale_executor.execute("stale-output", &cmd).await;
                let error = result.error.unwrap_or_default();
                assert!(!result.ok && error.contains(reason), "{change} {gesture}: {error}");
            }
        }
        check_events(&path, start, &[]);
    }
    let start = offset();
    execute(&live, &parse_dsl_line("move 1000,200").unwrap(), false).await;
    execute(&live, &parse_dsl_line("hold left").unwrap(), false).await;
    check_events(&path, start, &[]);

    let shift = parse_dsl_line("hold shift").unwrap();
    let release = parse_dsl_line("release").unwrap();
    let start = offset();
    execute(&live, &shift, wayland).await;
    check_events(&path, start, if wayland { &["key down"] } else { &[] });
    if wayland {
        execute(&live, &relative, true).await;
        check_events(&path, start, &["key down", "move 300,370"]);
    }
    execute(&live, &release, true).await;
    check_events(&path, start, if wayland { &["key down", "move 300,370", "key up"] } else { &[] });
    let start = offset();
    execute(&live, &release, true).await;
    check_events(&path, start, &[]);

    if wayland {
        let start = offset();
        execute(&live, &shift, true).await;
        execute(&live, &parse_dsl_line("hold a").unwrap(), true).await;
        execute(&live, &release, true).await;
        check_events(&path, start, &["key down", "key down", "key up", "key up"]);
        let trace = fs::read_to_string(&path).unwrap();
        let keys: Vec<_> = trace[start..]
            .lines()
            .filter_map(|line| line.trim().strip_prefix("sym: ")?.split_whitespace().next())
            .collect();
        assert_eq!(keys, ["Shift_L", "a", "a", "Shift_L"]);

        let start = offset();
        execute(&live, &shift, true).await;
        let text = serde_json::from_value(serde_json::json!({"type":"text","text": "\"\\'"})).unwrap();
        execute(&live, &text, true).await;
        execute(&live, &release, true).await;
        check_events(
            &path,
            start,
            &["key down", "key down", "key up", "key down", "key up", "key down", "key up", "key up"],
        );
        let trace = fs::read_to_string(&path).unwrap();
        for symbol in ["quotedbl", "backslash", "apostrophe"] {
            assert!(trace[start..].contains(&format!("sym: {symbol}")));
        }

        let start = offset();
        execute(&live, &shift, true).await;
        let payload = serde_json::from_str(r#"{"type":"text","text":"\"\nkey \"{f1}\""}"#).unwrap();
        execute(&live, &payload, false).await;
        check_events(&path, start, &["key down", "key up"]);

        let start = offset();
        execute(&live, &shift, true).await;
        let sleep = serde_json::from_str(r#"{"type":"sleep","ms":5000}"#).unwrap();
        tokio::join!(execute(&live, &sleep, false), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            // SAFETY: target is this isolated child, never the parent or process group.
            assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
        });
        check_events(&path, start, &["key down", "key up"]);

        // Failure and executor teardown release only the keyboard's owned key.
        let start = offset();
        execute(&live, &shift, true).await;
        execute(&live, &parse_dsl_line("move 1000,200").unwrap(), false).await;
        check_events(&path, start, &["key down", "key up"]);
        let start = offset();
        execute(&live, &shift, true).await;
        check_events(&path, start, &["key down"]);
        live.cancel_owned_input().await;
        check_events(&path, start, &["key down", "key up"]);
        let start = offset();
        execute(&live, &shift, true).await;
        check_events(&path, start, &["key down"]);
        drop(live);
        check_events(&path, start, &["key down", "key up"]);
    }
}
