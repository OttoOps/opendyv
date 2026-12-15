use serde::{Deserialize, Serialize};

use crate::ProtocolError;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CommandPoint {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CommandStyle {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fill: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stroke: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_style: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Placement {
    pub at: CommandPoint,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<CommandStyle>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InkTool {
    Pen,
    Pen2,
    Pen3,
    Pen4,
    Pen5,
    Pen6,
    Pen7,
    Bg,
    Eraser,
    Selection,
    Text1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InkGesture {
    Stroke,
    Hold,
    Lift,
    Move,
    Down,
    On,
    Off,
    Copy,
    Cut,
    Paste,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InkCommand {
    pub tool: InkTool,
    pub gesture: InkGesture,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub points: Vec<CommandPoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandKind {
    #[serde(rename = "move")]
    Move,
    #[serde(rename = "click")]
    Click,
    #[serde(rename = "drag")]
    Drag,
    #[serde(rename = "scroll")]
    Scroll,
    #[serde(rename = "press")]
    Press,
    #[serde(rename = "hold")]
    Hold,
    #[serde(rename = "hotkey")]
    Hotkey,
    #[serde(rename = "text")]
    Text,
    #[serde(rename = "sleep")]
    Sleep,
    #[serde(rename = "wait")]
    Wait,
    #[serde(rename = "stop")]
    Stop,
    #[serde(rename = "hangup")]
    Hangup,
    #[serde(rename = "release")]
    Release,
    #[serde(rename = "inspect")]
    Inspect,
    #[serde(rename = "box")]
    Box,
    #[serde(rename = "fill")]
    Fill,
    #[serde(rename = "rect")]
    Rect,
    #[serde(rename = "line")]
    Line,
    #[serde(rename = "platter")]
    Platter,
    #[serde(rename = "circle")]
    Circle,
    #[serde(rename = "arc")]
    Arc,
    #[serde(rename = "polyline")]
    Polyline,
    #[serde(rename = "label")]
    Label,
    #[serde(rename = "canvas")]
    Canvas,
    #[serde(rename = "ink")]
    Ink,
    #[serde(rename = "angle")]
    Angle,
    #[serde(rename = "confirm")]
    Confirm,
    #[serde(rename = "confirm.cancel")]
    CancelConfirmation,
    #[serde(rename = "canvas.list")]
    CanvasList,
    #[serde(rename = "annotations.clear")]
    ClearAnnotations,
    #[serde(rename = "task.activate")]
    TaskActivate,
    #[serde(rename = "task.dismiss")]
    TaskDismiss,
    #[serde(rename = "task.finish")]
    TaskFinish,
    #[serde(untagged)]
    Other(String),
}

/// Structured Skydive command body matching `SkydiveAppEvent.Command.Keys`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandBody {
    #[serde(rename = "type")]
    pub kind: CommandKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub absolute: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relative: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub button: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dy: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dx: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub character: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<CommandPoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<CommandPoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub center: Option<CommandPoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub radius: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub points: Option<Vec<CommandPoint>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<CommandPoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<CommandPoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<CommandStyle>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub degrees: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drawing_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canvas_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_degrees: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_degrees: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ink: Option<InkCommand>,
}

impl CommandBody {
    pub fn empty(kind: CommandKind) -> Self {
        Self {
            kind,
            x: None,
            y: None,
            absolute: None,
            relative: None,
            button: None,
            dy: None,
            dx: None,
            key: None,
            character: None,
            name: None,
            text: None,
            ms: None,
            from: None,
            to: None,
            center: None,
            radius: None,
            points: None,
            at: None,
            origin: None,
            size: None,
            title: None,
            style: None,
            degrees: None,
            timestamp: None,
            action: None,
            drawing_id: None,
            canvas_id: None,
            start_degrees: None,
            end_degrees: None,
            task_id: None,
            ink: None,
        }
    }
}

/// Parses a single line from Skydive's line-based command DSL (e.g. `move 120,240`, `click`,
/// `scroll -120,0`, `type hello`, `hotkey cmd+c`, `release`).
pub fn parse_dsl_line(line: &str) -> Result<CommandBody, ProtocolError> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(ProtocolError::InvalidCommand("empty command line".into()));
    }
    if trimmed.contains('\n') || trimmed.contains('\r') {
        return Err(ProtocolError::InvalidCommand("Invalid line break in a Skydive command.".into()));
    }

    let (verb, rest) = match trimmed.split_once(char::is_whitespace) {
        Some((v, r)) => (v, r.trim()),
        None => (trimmed, ""),
    };

    // Support `scrollDY` or `scrollDY,DX` shorthand observed in Skydive binary strings.
    if let Some(scroll_arg) = verb.strip_prefix("scroll")
        && !scroll_arg.is_empty()
        && rest.is_empty()
    {
        return parse_scroll(scroll_arg);
    }

    match verb {
        "move" => {
            let (x, y) = parse_xy(rest)?;
            let mut cmd = CommandBody::empty(CommandKind::Move);
            cmd.x = Some(x);
            cmd.y = Some(y);
            Ok(cmd)
        }
        "click" => {
            let mut cmd = CommandBody::empty(CommandKind::Click);
            if !rest.is_empty() {
                if let Ok((x, y)) = parse_xy(rest) {
                    cmd.x = Some(x);
                    cmd.y = Some(y);
                } else {
                    cmd.button = Some(rest.to_string());
                }
            }
            Ok(cmd)
        }
        "scroll" => parse_scroll(rest),
        "press" => {
            if rest.is_empty() {
                return Err(ProtocolError::InvalidCommand("press requires a key".into()));
            }
            let mut cmd = CommandBody::empty(CommandKind::Press);
            cmd.key = Some(rest.to_string());
            Ok(cmd)
        }
        "hold" => {
            if rest.is_empty() {
                return Err(ProtocolError::InvalidCommand("hold requires a key or button".into()));
            }
            let mut cmd = CommandBody::empty(CommandKind::Hold);
            let lower = rest.to_ascii_lowercase();
            if matches!(lower.as_str(), "left" | "right" | "middle") {
                cmd.button = Some(lower);
            } else {
                cmd.key = Some(rest.to_string());
            }
            Ok(cmd)
        }
        "hotkey" => {
            if rest.is_empty() {
                return Err(ProtocolError::InvalidCommand("hotkey requires a key sequence".into()));
            }
            let mut cmd = CommandBody::empty(CommandKind::Hotkey);
            cmd.name = Some(rest.to_string());
            Ok(cmd)
        }
        "type" | "text" => {
            let mut cmd = CommandBody::empty(CommandKind::Text);
            cmd.text = Some(rest.to_string());
            Ok(cmd)
        }
        "sleep" => {
            let ms: u64 = rest.parse().map_err(|_| ProtocolError::InvalidCommand("Invalid sleep duration.".into()))?;
            let mut cmd = CommandBody::empty(CommandKind::Sleep);
            cmd.ms = Some(ms);
            Ok(cmd)
        }
        "release" => {
            if !rest.is_empty() {
                return Err(ProtocolError::InvalidCommand("release takes no arguments and clears all holds.".into()));
            }
            Ok(CommandBody::empty(CommandKind::Release))
        }
        "inspect" => {
            if !rest.is_empty() {
                return Err(ProtocolError::InvalidCommand("inspect takes no arguments.".into()));
            }
            Ok(CommandBody::empty(CommandKind::Inspect))
        }
        "clear" | "annotations.clear" => {
            if !rest.is_empty() {
                return Err(ProtocolError::InvalidCommand("clear takes no arguments.".into()));
            }
            Ok(CommandBody::empty(CommandKind::ClearAnnotations))
        }
        "stop" => Ok(CommandBody::empty(CommandKind::Stop)),
        "hangup" => Ok(CommandBody::empty(CommandKind::Hangup)),
        "confirm" => {
            let mut cmd = CommandBody::empty(CommandKind::Confirm);
            if !rest.is_empty() {
                cmd.title = Some(rest.to_string());
            }
            Ok(cmd)
        }
        other => Err(ProtocolError::InvalidCommand(format!("Unsupported Skydive command: {other}"))),
    }
}

fn parse_xy(s: &str) -> Result<(f64, f64), ProtocolError> {
    let (xs, ys) = s.split_once(',').ok_or_else(|| ProtocolError::InvalidCommand("Expected X,Y.".into()))?;
    let x = xs.trim().parse::<f64>().map_err(|_| ProtocolError::InvalidCommand("Invalid Skydive point.".into()))?;
    let y = ys.trim().parse::<f64>().map_err(|_| ProtocolError::InvalidCommand("Invalid Skydive point.".into()))?;
    Ok((x, y))
}

fn parse_scroll(arg: &str) -> Result<CommandBody, ProtocolError> {
    let mut cmd = CommandBody::empty(CommandKind::Scroll);
    if let Some((dy_s, dx_s)) = arg.split_once(',') {
        cmd.dy =
            Some(dy_s.trim().parse::<f64>().map_err(|_| {
                ProtocolError::InvalidCommand("Use scrollDY or scrollDY,DX with integer pixels.".into())
            })?);
        cmd.dx =
            Some(dx_s.trim().parse::<f64>().map_err(|_| {
                ProtocolError::InvalidCommand("Use scrollDY or scrollDY,DX with integer pixels.".into())
            })?);
    } else {
        cmd.dy =
            Some(arg.trim().parse::<f64>().map_err(|_| {
                ProtocolError::InvalidCommand("Use scrollDY or scrollDY,DX with integer pixels.".into())
            })?);
        cmd.dx = Some(0.0);
    }
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dsl_commands() {
        let m = parse_dsl_line("move 640,360").unwrap();
        assert_eq!(m.kind, CommandKind::Move);
        assert_eq!(m.x, Some(640.0));
        assert_eq!(m.y, Some(360.0));

        let s = parse_dsl_line("scroll-120,40").unwrap();
        assert_eq!(s.kind, CommandKind::Scroll);
        assert_eq!(s.dy, Some(-120.0));
        assert_eq!(s.dx, Some(40.0));

        let s2 = parse_dsl_line("scroll 240,-15").unwrap();
        assert_eq!(s2.kind, CommandKind::Scroll);
        assert_eq!(s2.dy, Some(240.0));
        assert_eq!(s2.dx, Some(-15.0));

        let r = parse_dsl_line("release").unwrap();
        assert_eq!(r.kind, CommandKind::Release);

        assert!(parse_dsl_line("release extra").is_err());
    }

    #[test]
    fn parses_hold_buttons_and_keys() {
        for (input, expected) in [
            ("hold left", "left"),
            ("hold LEFT", "left"),
            ("hold Right", "right"),
            ("hold MIDDLE", "middle"),
            ("hold   middle  ", "middle"),
        ] {
            let cmd = parse_dsl_line(input).unwrap();
            assert_eq!(cmd.kind, CommandKind::Hold, "{input}");
            assert_eq!(cmd.button.as_deref(), Some(expected), "{input}");
            assert_eq!(cmd.key, None, "{input}");
        }

        for (input, expected) in [
            ("hold shift", "shift"),
            ("hold Control", "Control"),
            ("hold arrowleft", "arrowleft"),
            ("hold delete", "delete"),
            ("hold a", "a"),
        ] {
            let cmd = parse_dsl_line(input).unwrap();
            assert_eq!(cmd.kind, CommandKind::Hold, "{input}");
            assert_eq!(cmd.button, None, "{input}");
            assert_eq!(cmd.key.as_deref(), Some(expected), "{input}");
        }

        assert!(parse_dsl_line("hold").is_err());
        assert!(parse_dsl_line("hold   ").is_err());
    }

    #[test]
    fn parses_press_click_hotkey_text_and_control_dsl() {
        let p = parse_dsl_line("press delete").unwrap();
        assert_eq!(p.kind, CommandKind::Press);
        assert_eq!(p.key.as_deref(), Some("delete"));
        assert!(parse_dsl_line("press").is_err());

        let c_bare = parse_dsl_line("click").unwrap();
        assert_eq!(c_bare.kind, CommandKind::Click);
        assert_eq!(c_bare.x, None);
        assert_eq!(c_bare.y, None);
        assert_eq!(c_bare.button, None);

        let c_btn = parse_dsl_line("click right").unwrap();
        assert_eq!(c_btn.kind, CommandKind::Click);
        assert_eq!(c_btn.button.as_deref(), Some("right"));
        assert_eq!(c_btn.x, None);

        let c_xy = parse_dsl_line("click 120,240").unwrap();
        assert_eq!(c_xy.kind, CommandKind::Click);
        assert_eq!(c_xy.x, Some(120.0));
        assert_eq!(c_xy.y, Some(240.0));
        assert_eq!(c_xy.button, None);

        let hk = parse_dsl_line("hotkey ctrl+shift+c").unwrap();
        assert_eq!(hk.kind, CommandKind::Hotkey);
        assert_eq!(hk.name.as_deref(), Some("ctrl+shift+c"));
        assert!(parse_dsl_line("hotkey").is_err());

        let t = parse_dsl_line("type hello world").unwrap();
        assert_eq!(t.kind, CommandKind::Text);
        assert_eq!(t.text.as_deref(), Some("hello world"));

        let sl = parse_dsl_line("sleep 250").unwrap();
        assert_eq!(sl.kind, CommandKind::Sleep);
        assert_eq!(sl.ms, Some(250));
        assert!(parse_dsl_line("sleep nope").is_err());

        assert_eq!(parse_dsl_line("stop").unwrap().kind, CommandKind::Stop);
        assert_eq!(parse_dsl_line("hangup").unwrap().kind, CommandKind::Hangup);
        assert_eq!(parse_dsl_line("inspect").unwrap().kind, CommandKind::Inspect);
        assert!(parse_dsl_line("inspect extra").is_err());
        assert_eq!(parse_dsl_line("clear").unwrap().kind, CommandKind::ClearAnnotations);
        assert!(parse_dsl_line("clear extra").is_err());
        assert_eq!(parse_dsl_line("confirm Proceed?").unwrap().title.as_deref(), Some("Proceed?"));

        assert!(parse_dsl_line("").is_err());
        assert!(parse_dsl_line("   ").is_err());
        assert!(parse_dsl_line("click\nmove 1,2").is_err());
        assert!(parse_dsl_line("unknown_cmd").is_err());
    }

    #[test]
    fn deserializes_json_command_body() {
        let raw = r#"{"type":"click","x":100,"y":200,"button":"left"}"#;
        let cmd: CommandBody = serde_json::from_str(raw).unwrap();
        assert_eq!(cmd.kind, CommandKind::Click);
        assert_eq!(cmd.x, Some(100.0));
        assert_eq!(cmd.y, Some(200.0));
        assert_eq!(cmd.button.as_deref(), Some("left"));
    }
}
