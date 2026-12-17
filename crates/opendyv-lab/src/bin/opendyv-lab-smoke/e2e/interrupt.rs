use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use opendyv_lab::mock::{MockPeer, PeerAction};
use opendyv_lab::record::{Event, Record};
use opendyv_platform::DisplayServer;
use opendyv_protocol::{CommandBody, CommandKind, parse_dsl_line};
use serde_json::Value;

use super::{LiveSession, expect_closed, ready, with_mock};
use crate::expect::LogTail;
use crate::supervisor::{Supervisor, deadline, pause};
use crate::{Context, HEIGHT, WIDTH};

const SETTLE: Duration = Duration::from_millis(750);
const SIGNAL_KEYS_BACK: Duration = Duration::from_millis(1500);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Scenario {
    CopyInTerminal,
    CopyInEditor,
    FocusToTerminal,
    FocusToEditor,
    LocalCtrlC,
    Sigint,
    PeerDisconnect,
}

impl Scenario {
    fn starts_in_terminal(self) -> bool {
        !matches!(self, Self::CopyInEditor | Self::FocusToTerminal)
    }

    fn reaches_terminal(self) -> bool {
        matches!(self, Self::CopyInTerminal | Self::FocusToTerminal | Self::LocalCtrlC)
    }

    fn reaches_editor(self) -> bool {
        matches!(self, Self::CopyInEditor | Self::FocusToEditor)
    }

    fn expected(self) -> &'static str {
        match self {
            Self::LocalCtrlC => "reason=local_interrupt source=terminal",
            Self::Sigint => "reason=local_interrupt source=process",
            Self::CopyInTerminal
            | Self::CopyInEditor
            | Self::FocusToTerminal
            | Self::FocusToEditor
            | Self::PeerDisconnect => "reason=remote_close",
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Rect {
    x: i64,
    y: i64,
    width: i64,
    height: i64,
}

impl Rect {
    fn center(self) -> (i64, i64) {
        (self.x + self.width / 2, self.y + self.height / 2)
    }
}

struct Desktop {
    session: DisplayServer,
}

impl Desktop {
    fn backend(&self) -> &'static str {
        if self.session == DisplayServer::X11 { "x11" } else { "wayland" }
    }

    fn x11_window(&self, supervisor: &mut Supervisor, pid: i32, until: Instant) -> Result<Option<u64>> {
        let found = supervisor.try_run(
            "xdotool",
            ["search", "--all", "--onlyvisible", "--pid", &pid.to_string(), "--name", "^opendyv-lab$"],
            until,
        )?;
        let ids: Vec<u64> = found.stdout_text().lines().filter_map(|line| line.trim().parse().ok()).collect();
        Ok(match ids[..] {
            [id] => Some(id),
            _ => None,
        })
    }

    fn sway_node(&self, supervisor: &mut Supervisor, pid: i32, until: Instant) -> Result<Option<(Rect, bool)>> {
        let tree = supervisor.try_run("swaymsg", ["--raw", "--type", "get_tree"], until)?;
        let Ok(tree) = serde_json::from_slice::<Value>(&tree.stdout) else { return Ok(None) };
        Ok(find_node(&tree, pid))
    }

    fn place(&self, supervisor: &mut Supervisor, pid: i32, left: bool, wait: Duration) -> Result<Rect> {
        let x = if left { 0 } else { i64::from(WIDTH) / 2 };
        let width = i64::from(WIDTH) / 2;
        if self.session == DisplayServer::Wayland {
            return supervisor.wait_for(wait, "sway to tile the window into its half", |supervisor, until| {
                Ok(self
                    .sway_node(supervisor, pid, until)?
                    .map(|(rect, _)| rect)
                    .filter(|r| r.x == x && r.width == width))
            });
        }
        let id = supervisor
            .wait_for(wait, "the lab window to map", |supervisor, until| self.x11_window(supervisor, pid, until))?;
        let geometry = format!("0,{x},0,{width},{}", i64::from(HEIGHT) * 5 / 6);
        supervisor.run("wmctrl", ["-i", "-r", &format!("{id:#x}"), "-e", &geometry], deadline(wait)?)?;
        supervisor.wait_for(wait, "openbox to move the window into its half", |supervisor, until| {
            let info = supervisor.try_run("xwininfo", ["-id", &id.to_string()], until)?.stdout_text();
            Ok(parse_xwininfo(&info).filter(|r| r.x >= x && r.x < x + width / 2 && r.width == width))
        })
    }

    fn focus(&self, supervisor: &mut Supervisor, pid: i32, wait: Duration) -> Result<()> {
        if self.session == DisplayServer::Wayland {
            supervisor.run("swaymsg", ["--raw", &format!("[pid={pid}] focus")], deadline(wait)?)?;
        } else {
            let id = supervisor
                .wait_for(wait, "the lab window to map", |supervisor, until| self.x11_window(supervisor, pid, until))?;
            supervisor.run("xdotool", ["windowactivate", "--sync", &id.to_string()], deadline(wait)?)?;
        }
        self.expect_focus(supervisor, pid, wait)
    }

    fn expect_focus(&self, supervisor: &mut Supervisor, pid: i32, wait: Duration) -> Result<()> {
        supervisor.wait_for(wait, &format!("window of pid {pid} to take focus"), |supervisor, until| {
            if self.session == DisplayServer::Wayland {
                return Ok(self.sway_node(supervisor, pid, until)?.and_then(|(_, focused)| focused.then_some(())));
            }
            let Some(id) = self.x11_window(supervisor, pid, until)? else { return Ok(None) };
            let focus = supervisor.try_run("xdotool", ["getwindowfocus"], until)?;
            Ok((focus.stdout_text().trim().parse::<u64>().ok() == Some(id)).then_some(()))
        })
    }

    fn close(&self, supervisor: &mut Supervisor, pid: i32, wait: Duration) -> Result<()> {
        if self.session == DisplayServer::Wayland {
            supervisor.run("swaymsg", ["--raw", &format!("[pid={pid}] kill")], deadline(wait)?)?;
            return Ok(());
        }
        let id = supervisor
            .wait_for(wait, "the lab window to map", |supervisor, until| self.x11_window(supervisor, pid, until))?;
        supervisor.run("wmctrl", ["-ic", &format!("{id:#x}")], deadline(wait)?)?;
        Ok(())
    }
}

fn find_node(node: &Value, pid: i32) -> Option<(Rect, bool)> {
    if node["pid"] == pid {
        let rect = &node["rect"];
        let field = |name: &str| rect[name].as_i64();
        let rect = Rect { x: field("x")?, y: field("y")?, width: field("width")?, height: field("height")? };
        return Some((rect, node["focused"] == true));
    }
    ["nodes", "floating_nodes"]
        .iter()
        .filter_map(|key| node[key].as_array())
        .flatten()
        .find_map(|child| find_node(child, pid))
}

fn parse_xwininfo(info: &str) -> Option<Rect> {
    let field = |name: &str| {
        info.lines().find_map(|line| line.trim().strip_prefix(name).and_then(|value| value.trim().parse().ok()))
    };
    Some(Rect {
        x: field("Absolute upper-left X:")?,
        y: field("Absolute upper-left Y:")?,
        width: field("Width:")?,
        height: field("Height:")?,
    })
}

fn strip_ansi(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            plain.push(ch);
            continue;
        }
        if chars.next() == Some('[') {
            for code in chars.by_ref() {
                if ('@'..='~').contains(&code) {
                    break;
                }
            }
        }
    }
    plain
}

fn shutdown_reason(transcript: &str) -> Result<String> {
    let plain = strip_ansi(transcript);
    let ended: Vec<&str> = plain.lines().filter(|line| line.contains("Session ended")).collect();
    let [line] = ended[..] else { bail!("expected one \"Session ended\" line, found {ended:?}") };
    let fields = line.split_once("Session ended").map_or("", |(_, fields)| fields).trim();
    Ok(fields.to_owned())
}

fn copy_keys(records: &[Record]) -> usize {
    records
        .iter()
        .filter(|record| matches!(&record.event, Event::Key { code, pressed: true, .. } if code == "KeyC"))
        .count()
}

fn control_released_after_copy(records: &[Record]) -> bool {
    let copied = records
        .iter()
        .position(|record| matches!(&record.event, Event::Key { code, pressed: true, .. } if code == "KeyC"));
    copied.is_some_and(|at| {
        records[at..]
            .iter()
            .any(|record| matches!(&record.event, Event::Key { code, pressed: false, .. } if code == "ControlLeft"))
    })
}

fn wait_presented(supervisor: &mut Supervisor, log: &mut LogTail, wait: Duration, what: &str) -> Result<()> {
    log.wait(supervisor, wait, what, |event| matches!(event, Event::Presented { .. })).map(drop)
}

fn cli_pid(supervisor: &mut Supervisor, transcript: &Path, wait: Duration) -> Result<i32> {
    supervisor.wait_for(wait, "the terminal to start the CLI", |_, _| {
        let text = match fs::read_to_string(transcript) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        Ok(text.lines().next().and_then(|line| line.strip_prefix("terminal child ")?.trim().parse().ok()))
    })
}

fn interrupt_cli(terminal: i32, cli: i32) -> Result<()> {
    let stat = fs::read_to_string(format!("/proc/{cli}/stat")).context("the CLI exited before SIGINT")?;
    let parent = stat.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().nth(1)?.parse::<i32>().ok());
    ensure!(parent == Some(terminal), "pid {cli} is not the terminal's CLI");
    // SAFETY: kill only signals the CLI, whose parent the terminal still is.
    if unsafe { libc::kill(cli, libc::SIGINT) } != 0 {
        return Err(io::Error::last_os_error()).context("cannot interrupt the CLI");
    }
    Ok(())
}

fn type_local_ctrl_c(terminal: i32) -> Result<()> {
    // SAFETY: kill only signals the lab terminal this runner started.
    if unsafe { libc::kill(terminal, libc::SIGUSR1) } != 0 {
        return Err(io::Error::last_os_error()).context("cannot type Ctrl+C into the terminal");
    }
    Ok(())
}

pub fn verify(
    supervisor: &mut Supervisor,
    context: &Context,
    session: DisplayServer,
    mut after_exit: impl FnMut(&mut Supervisor, Instant) -> Result<()>,
) -> Result<()> {
    let wait = context.timeout;
    let desktop = Desktop { session };
    let backend = desktop.backend();
    let editor_log_path = supervisor.dir().join("interrupt-editor.jsonl");
    let mut editor_log = LogTail::new(&editor_log_path);
    let editor = supervisor.start(
        "opendyv-lab-editor",
        context.lab_bin,
        [
            OsStr::new("--backend"),
            OsStr::new(backend),
            OsStr::new("--windowed"),
            OsStr::new("--log"),
            editor_log_path.as_os_str(),
        ],
    )?;
    wait_presented(supervisor, &mut editor_log, wait, "the editor window")?;
    let scenarios = [
        Scenario::CopyInTerminal,
        Scenario::CopyInEditor,
        Scenario::FocusToTerminal,
        Scenario::FocusToEditor,
        Scenario::LocalCtrlC,
        Scenario::Sigint,
        Scenario::PeerDisconnect,
    ];
    for scenario in scenarios {
        exercise(supervisor, context, &desktop, scenario, editor, &mut editor_log, &mut after_exit)
            .with_context(|| format!("interrupt scenario {scenario:?}"))?;
    }
    let child = supervisor.expect_daemon_exit(editor)?;
    let until = deadline(wait)?;
    desktop.close(supervisor, editor, wait)?;
    supervisor.finish_expected_daemon(child, until).map(drop)
}

fn exercise(
    supervisor: &mut Supervisor,
    context: &Context,
    desktop: &Desktop,
    scenario: Scenario,
    editor: i32,
    editor_log: &mut LogTail,
    after_exit: &mut impl FnMut(&mut Supervisor, Instant) -> Result<()>,
) -> Result<()> {
    let wait = context.timeout;
    let name = format!("opendyv-lab-terminal-{scenario:?}");
    let terminal_log_path = supervisor.dir().join(format!("interrupt-terminal-{scenario:?}.jsonl"));
    let transcript_path = supervisor.dir().join("logs").join(format!("{name}.log"));
    with_mock(wait, MockPeer::new(), None, |runtime, server, peer, token| {
        let base = server.backend_base_url();
        let mut terminal_log = LogTail::new(&terminal_log_path);
        let args = [
            OsStr::new("--backend"),
            OsStr::new(desktop.backend()),
            OsStr::new("--terminal"),
            OsStr::new("--log"),
            terminal_log_path.as_os_str(),
            OsStr::new("--"),
            context.app_bin.as_os_str(),
            OsStr::new("run"),
            OsStr::new("--no-audio"),
            OsStr::new("--no-ice-servers"),
            OsStr::new("--backend-url"),
            OsStr::new(&base),
        ];
        let terminal = supervisor.start_with(&name, context.lab_bin, args, &[("OPENDYV_ACCESS_TOKEN", token)], None)?;
        wait_presented(supervisor, &mut terminal_log, wait, "the terminal window")?;
        let terminal_rect = desktop.place(supervisor, terminal, false, wait)?;
        let editor_rect = desktop.place(supervisor, editor, true, wait)?;
        let cli = cli_pid(supervisor, &transcript_path, wait)?;
        supervisor.wait_for(wait, "live DataChannel", |_, _| Ok(peer.observation().channel_opened.then_some(())))?;
        let (start, target) = if scenario.starts_in_terminal() {
            (terminal, editor_rect.center())
        } else {
            (editor, terminal_rect.center())
        };
        desktop.focus(supervisor, start, wait)?;
        editor_log.drain(supervisor)?;
        let mut session = LiveSession { runtime, peer, wait, batch: 0, ids: Vec::new() };
        let dsl = |id: &str, line: &str| Ok::<_, anyhow::Error>(ready(id, parse_dsl_line(line)?));
        let (center_x, center_y) = terminal_rect.center();
        session.commands(supervisor, vec![dsl("arm", &format!("move {center_x},{center_y}"))?])?;
        let until = deadline(wait)?;
        let child = supervisor.expect_daemon_exit(terminal)?;
        match scenario {
            Scenario::CopyInTerminal | Scenario::CopyInEditor | Scenario::LocalCtrlC => {
                session.commands(supervisor, vec![dsl("copy", "hotkey ctrl+c")?])?;
            }
            Scenario::FocusToTerminal | Scenario::FocusToEditor => {
                let (x, y) = target;
                session.commands(supervisor, vec![dsl("focus", &format!("click {x},{y}"))?])?;
                let focused = if scenario == Scenario::FocusToTerminal { terminal } else { editor };
                desktop.expect_focus(supervisor, focused, wait)?;
                let chord = vec![dsl("hold", "hold ctrl")?, dsl("copy", "press c")?, dsl("release", "release")?];
                session.commands(supervisor, chord)?;
            }
            Scenario::Sigint => interrupt_cli(terminal, cli)?,
            Scenario::PeerDisconnect => session.send(PeerAction::Disconnect)?,
        }
        let (mut terminal_records, mut editor_records) = (Vec::new(), Vec::new());
        if scenario.reaches_terminal() || scenario.reaches_editor() {
            let (log, records, window) = if scenario.reaches_terminal() {
                (&mut terminal_log, &mut terminal_records, "terminal")
            } else {
                (&mut *editor_log, &mut editor_records, "editor")
            };
            records.push(log.wait(
                supervisor,
                wait,
                &format!("the copy shortcut in the {window}"),
                |event| matches!(event, Event::Key { code, pressed: true, .. } if code == "KeyC"),
            )?);
            pause(SETTLE)?;
            supervisor.check_daemons()?;
            ensure!(
                !fs::read_to_string(&transcript_path)?.contains("Session ended"),
                "the CLI stopped after a copy shortcut reached the {window}"
            );
            ensure!(
                session.peer.observation().connection_state
                    == Some(webrtc::peer_connection::RTCPeerConnectionState::Connected),
                "the session closed after a copy shortcut reached the {window}"
            );
            if scenario == Scenario::LocalCtrlC {
                pause(SIGNAL_KEYS_BACK - SETTLE)?;
                type_local_ctrl_c(terminal)?;
            } else {
                session.send_commands(vec![ready("stop", CommandBody::empty(CommandKind::Stop))])?;
            }
        }
        supervisor.finish_expected_daemon(child, until)?;
        if scenario != Scenario::PeerDisconnect {
            expect_closed(supervisor, peer, cli, until)?;
        } else {
            supervisor.wait_for(
                until.saturating_duration_since(Instant::now()),
                "the CLI's workers to exit",
                |_, _| Ok(crate::supervisor::process_group_empty(cli)?.then_some(())),
            )?;
        }
        after_exit(supervisor, until)?;
        let transcript = fs::read_to_string(&transcript_path)?;
        ensure!(!transcript.contains(token), "the terminal transcript exposed the synthetic access token");
        let reason = shutdown_reason(&transcript)?;
        ensure!(reason == scenario.expected(), "expected {}, the CLI recorded {reason}", scenario.expected());
        let echoed = strip_ansi(&transcript).contains("^C");
        ensure!(echoed == scenario.reaches_terminal(), "terminal echoed ^C: {echoed}, expected {}", !echoed);
        terminal_records.extend(terminal_log.drain(supervisor)?);
        editor_records.extend(editor_log.drain(supervisor)?);
        let (in_terminal, in_editor) = (copy_keys(&terminal_records), copy_keys(&editor_records));
        let expected = (usize::from(scenario.reaches_terminal()), usize::from(scenario.reaches_editor()));
        ensure!(
            (in_terminal, in_editor) == expected,
            "copy shortcut reached the terminal {in_terminal} and the editor {in_editor} times, expected {expected:?}"
        );
        if scenario.reaches_terminal() {
            ensure!(control_released_after_copy(&terminal_records), "Control stayed held after the interrupt");
        }
        if scenario.reaches_editor() {
            ensure!(control_released_after_copy(&editor_records), "Control stayed held after the copy shortcut");
        }
        ensure!(Instant::now() < until, "timed out checking {scenario:?}");
        (context.say)(&format!("interrupt {scenario:?}: CLI recorded \"{reason}\", ^C echoed: {echoed}"));
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_recorded_reason_is_read_from_a_colored_terminal_transcript() {
        let transcript = "terminal child 42\r\n^C\r\n\u{1b}[2m2026-12-16T00:00:00Z\u{1b}[0m \u{1b}[32m INFO\u{1b}[0m \
             \u{1b}[2mopendyv::runner::shutdown\u{1b}[0m\u{1b}[2m:\u{1b}[0m Session ended \u{1b}[3mreason\u{1b}[0m\
             \u{1b}[2m=\u{1b}[0mlocal_interrupt \u{1b}[3msource\u{1b}[0m\u{1b}[2m=\u{1b}[0mterminal\r\n";
        assert_eq!(shutdown_reason(transcript).unwrap(), "reason=local_interrupt source=terminal");
        assert!(shutdown_reason("no reason\n").is_err());
        assert!(shutdown_reason("Session ended reason=unknown\nSession ended reason=failure\n").is_err());
    }

    #[test]
    fn sway_nodes_are_found_by_pid_with_their_focus() {
        let tree = serde_json::json!({"nodes": [{"nodes": [
            {"pid": 7, "focused": false, "rect": {"x": 0, "y": 0, "width": 640, "height": 720}},
            {"pid": 9, "focused": true, "rect": {"x": 640, "y": 0, "width": 640, "height": 720}},
        ]}]});
        let (rect, focused) = find_node(&tree, 9).unwrap();
        assert!(focused && rect.center() == (960, 360));
        assert!(find_node(&tree, 8).is_none());
    }

    #[test]
    fn xwininfo_geometry_is_parsed_from_absolute_coordinates() {
        let info = "  Absolute upper-left X:  640\n  Absolute upper-left Y:  23\n  Relative upper-left X:  0\n  \
                    Width: 640\n  Height: 577\n";
        assert_eq!(parse_xwininfo(info).unwrap().center(), (960, 311));
    }
}
