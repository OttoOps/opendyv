use serde::{Deserialize, Deserializer, Serialize};

use crate::ProtocolError;

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct CommandPoint {
    pub x: f64,
    pub y: f64,
}

impl<'de> Deserialize<'de> for CommandPoint {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum WirePoint {
            Pair([f64; 2]),
            Obj { x: f64, y: f64 },
        }
        match WirePoint::deserialize(deserializer)? {
            WirePoint::Pair([x, y]) | WirePoint::Obj { x, y } => Ok(Self { x, y }),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WireInkPoint {
    Coordinates(String),
    Numeric(CommandPoint),
}

impl WireInkPoint {
    fn decode(self, ink: bool) -> Result<CommandPoint, &'static str> {
        match self {
            Self::Numeric(point) => Ok(point),
            Self::Coordinates(pair) if ink => {
                let number = |s: &str| s.parse::<f64>().ok().filter(|v| v.is_finite()).ok_or("invalid ink coordinate");
                let (x, y) = pair.split_once(',').ok_or("invalid ink point")?;
                Ok(CommandPoint { x: number(x)?, y: number(y)? })
            }
            Self::Coordinates(_) => Err("expected numeric point"),
        }
    }
}

pub(crate) fn deserialize_ink_points<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<CommandPoint>, D::Error> {
    Vec::<WireInkPoint>::deserialize(d)?.into_iter().map(|p| p.decode(true).map_err(serde::de::Error::custom)).collect()
}

fn deserialize_opt_string_or_value<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Ok(Option::<serde_json::Value>::deserialize(deserializer)?.map(|v| match v {
        serde_json::Value::String(s) => s,
        other => other.to_string(),
    }))
}

fn deserialize_opt_f64_lenient<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
    Ok(Option::<serde_json::Value>::deserialize(deserializer)?.and_then(|v| v.as_f64()))
}

fn deserialize_opt_point_lenient<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<CommandPoint>, D::Error> {
    let Some(value) = Option::<serde_json::Value>::deserialize(deserializer)? else {
        return Ok(None);
    };
    if let Ok(pt) = serde_json::from_value::<CommandPoint>(value.clone()) {
        return Ok(Some(pt));
    }
    for nested_key in ["at", "point", "origin", "center"] {
        if let Some(nested) = value.get(nested_key)
            && let Ok(pt) = serde_json::from_value::<CommandPoint>(nested.clone())
        {
            return Ok(Some(pt));
        }
    }
    Err(serde::de::Error::custom("invalid command point"))
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CommandStyle {
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_opt_string_or_value")]
    pub fill: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_opt_string_or_value")]
    pub stroke: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_opt_string_or_value")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_opt_f64_lenient")]
    pub width: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_opt_string_or_value")]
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
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "deserialize_ink_points")]
    pub points: Vec<CommandPoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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

impl<'de> Deserialize<'de> for CommandKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        let normalized = raw.strip_prefix("computer.").unwrap_or(&raw);
        Ok(match normalized {
            "move" => Self::Move,
            "click" => Self::Click,
            "drag" => Self::Drag,
            "scroll" => Self::Scroll,
            "press" => Self::Press,
            "hold" => Self::Hold,
            "hotkey" => Self::Hotkey,
            "text" => Self::Text,
            "sleep" => Self::Sleep,
            "wait" => Self::Wait,
            "stop" => Self::Stop,
            "hangup" => Self::Hangup,
            "release" => Self::Release,
            "inspect" => Self::Inspect,
            "box" => Self::Box,
            "fill" => Self::Fill,
            "rect" => Self::Rect,
            "line" => Self::Line,
            "platter" => Self::Platter,
            "circle" => Self::Circle,
            "arc" => Self::Arc,
            "polyline" => Self::Polyline,
            "label" => Self::Label,
            "canvas" => Self::Canvas,
            "ink" => Self::Ink,
            "angle" => Self::Angle,
            "confirm" => Self::Confirm,
            "confirm.cancel" => Self::CancelConfirmation,
            "canvas.list" => Self::CanvasList,
            "annotations.clear" => Self::ClearAnnotations,
            "task.activate" => Self::TaskActivate,
            "task.dismiss" => Self::TaskDismiss,
            "task.finish" => Self::TaskFinish,
            _ => Self::Other(raw),
        })
    }
}

/// Structured Skydive command body matching `SkydiveAppEvent.Command.Keys`.
#[derive(Debug, Clone, PartialEq, Serialize)]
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

#[derive(Deserialize)]
#[serde(untagged)]
enum WireAxis {
    Number(f64),
    Object {
        #[serde(default)]
        absolute: Option<f64>,
        #[serde(default)]
        relative: Option<f64>,
    },
}

impl WireAxis {
    fn decode(self) -> Result<(f64, Option<bool>, Option<bool>), &'static str> {
        match self {
            Self::Number(v) => Ok((v, None, None)),
            Self::Object { absolute: Some(v), relative: None } => Ok((v, Some(true), None)),
            Self::Object { absolute: None, relative: Some(v) } => Ok((v, None, Some(true))),
            Self::Object { absolute: Some(_), relative: Some(_) } => {
                Err("axis cannot specify both absolute and relative coordinates")
            }
            Self::Object { absolute: None, relative: None } => {
                Err("axis object must specify either absolute or relative")
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WireTimestamp {
    Int(u64),
    Float(f64),
}

impl WireTimestamp {
    fn try_into_u64(self) -> Result<u64, &'static str> {
        match self {
            Self::Int(v) => Ok(v),
            Self::Float(v) if v.is_finite() && v >= 0.0 && v <= u64::MAX as f64 => Ok(v.round() as u64),
            Self::Float(_) => Err("duration/timestamp must be a non-negative finite number"),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WireStringOrInt {
    String(String),
    Int(i64),
    Uint(u64),
}

impl WireStringOrInt {
    fn into_string(self) -> String {
        match self {
            Self::String(s) => s,
            Self::Int(n) => n.to_string(),
            Self::Uint(n) => n.to_string(),
        }
    }
}

impl<'de> Deserialize<'de> for CommandBody {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct RawCommandBody {
            #[serde(rename = "type")]
            kind: CommandKind,
            #[serde(default)]
            x: Option<WireAxis>,
            #[serde(default)]
            y: Option<WireAxis>,
            #[serde(default)]
            absolute: Option<bool>,
            #[serde(default)]
            relative: Option<bool>,
            #[serde(default)]
            button: Option<String>,
            #[serde(default)]
            dy: Option<f64>,
            #[serde(default)]
            dx: Option<f64>,
            #[serde(default)]
            key: Option<String>,
            #[serde(default)]
            character: Option<String>,
            #[serde(default)]
            name: Option<String>,
            #[serde(default)]
            text: Option<String>,
            #[serde(default)]
            ms: Option<WireTimestamp>,
            #[serde(default, deserialize_with = "deserialize_opt_point_lenient")]
            from: Option<CommandPoint>,
            #[serde(default, deserialize_with = "deserialize_opt_point_lenient")]
            to: Option<CommandPoint>,
            #[serde(default, deserialize_with = "deserialize_opt_point_lenient")]
            center: Option<CommandPoint>,
            #[serde(default)]
            radius: Option<f64>,
            #[serde(default, deserialize_with = "crate::deserialize_present")]
            points: Option<Vec<WireInkPoint>>,
            #[serde(default, deserialize_with = "deserialize_opt_point_lenient")]
            at: Option<CommandPoint>,
            #[serde(default, deserialize_with = "deserialize_opt_point_lenient")]
            origin: Option<CommandPoint>,
            #[serde(default)]
            size: Option<serde_json::Value>,
            #[serde(default)]
            title: Option<String>,
            #[serde(default)]
            style: Option<CommandStyle>,
            #[serde(default)]
            degrees: Option<f64>,
            #[serde(default)]
            timestamp: Option<WireTimestamp>,
            #[serde(default)]
            action: Option<String>,
            #[serde(default)]
            drawing_id: Option<String>,
            #[serde(default)]
            canvas_id: Option<String>,
            #[serde(default)]
            start_degrees: Option<f64>,
            #[serde(default)]
            end_degrees: Option<f64>,
            #[serde(default)]
            task_id: Option<WireStringOrInt>,
            #[serde(default)]
            ink: Option<InkCommand>,
            // Top-level ink command fields sent by Skydive.app on `computer.ink`.
            #[serde(default)]
            tool: Option<serde_json::Value>,
            #[serde(default, deserialize_with = "crate::deserialize_present")]
            gesture: Option<serde_json::Value>,
            #[serde(default)]
            color: Option<String>,
            #[serde(default)]
            speed: Option<f64>,
        }

        let raw = RawCommandBody::deserialize(deserializer)?;
        let (x, x_abs, x_rel) = match raw.x {
            Some(axis) => {
                let (v, abs, rel) = axis.decode().map_err(serde::de::Error::custom)?;
                (Some(v), abs, rel)
            }
            None => (None, None, None),
        };
        let (y, y_abs, y_rel) = match raw.y {
            Some(axis) => {
                let (v, abs, rel) = axis.decode().map_err(serde::de::Error::custom)?;
                (Some(v), abs, rel)
            }
            None => (None, None, None),
        };
        let inferred_rel = x_rel.or(y_rel);
        let inferred_abs = x_abs.or(y_abs);
        if inferred_rel.is_some() && inferred_abs.is_some() {
            return Err(serde::de::Error::custom("x and y must use the same coordinate mode"));
        }
        if (inferred_rel.is_some() && (raw.relative == Some(false) || raw.absolute == Some(true)))
            || (inferred_abs.is_some() && (raw.absolute == Some(false) || raw.relative == Some(true)))
        {
            return Err(serde::de::Error::custom("coordinate flags conflict with axis mode"));
        }
        let absolute = raw.absolute.or(inferred_abs);
        let relative = raw.relative.or(inferred_rel);

        let ms = raw.ms.map(WireTimestamp::try_into_u64).transpose().map_err(serde::de::Error::custom)?;
        let timestamp = raw.timestamp.map(WireTimestamp::try_into_u64).transpose().map_err(serde::de::Error::custom)?;

        let points = raw
            .points
            .map(|points| {
                points.into_iter().map(|p| p.decode(raw.kind == CommandKind::Ink)).collect::<Result<Vec<_>, _>>()
            })
            .transpose()
            .map_err(serde::de::Error::custom)?;
        let ink = match raw.ink {
            Some(ink) => Some(ink),
            None if raw.kind == CommandKind::Ink => match raw.tool {
                Some(tool_val) => {
                    let tool: InkTool = serde_json::from_value(tool_val).map_err(serde::de::Error::custom)?;
                    let gesture = match raw.gesture {
                        Some(gesture_val) => {
                            serde_json::from_value::<InkGesture>(gesture_val).map_err(serde::de::Error::custom)?
                        }
                        None => InkGesture::Stroke,
                    };
                    Some(InkCommand {
                        tool,
                        gesture,
                        color: raw.color,
                        size: raw.size.as_ref().and_then(serde_json::Value::as_f64),
                        speed: raw.speed,
                        points: points.clone().unwrap_or_default(),
                        text: raw.text.clone(),
                    })
                }
                None => return Err(serde::de::Error::missing_field("tool")),
            },
            None => None,
        };

        Ok(Self {
            kind: raw.kind,
            x,
            y,
            absolute,
            relative,
            button: raw.button,
            dy: raw.dy,
            dx: raw.dx,
            key: raw.key,
            character: raw.character,
            name: raw.name,
            text: raw.text,
            ms,
            from: raw.from,
            to: raw.to,
            center: raw.center,
            radius: raw.radius,
            points,
            at: raw.at,
            origin: raw.origin,
            size: raw.size,
            title: raw.title,
            style: raw.style,
            degrees: raw.degrees,
            timestamp,
            action: raw.action,
            drawing_id: raw.drawing_id,
            canvas_id: raw.canvas_id,
            start_degrees: raw.start_degrees,
            end_degrees: raw.end_degrees,
            task_id: raw.task_id.map(WireStringOrInt::into_string),
            ink,
        })
    }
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

    #[test]
    fn deserializes_live_prefixed_skydive_commands() {
        let mv: CommandBody =
            serde_json::from_str(r#"{"type":"computer.move","x":{"absolute":512},"y":{"absolute":384}}"#).unwrap();
        assert_eq!(mv.kind, CommandKind::Move);
        assert_eq!(mv.x, Some(512.0));
        assert_eq!(mv.y, Some(384.0));
        assert_eq!(mv.absolute, Some(true));
        assert_eq!(mv.relative, None);

        let drag: CommandBody =
            serde_json::from_str(r#"{"type":"computer.drag","button":"left","from":[10,20],"to":[30,40]}"#).unwrap();
        assert_eq!(drag.kind, CommandKind::Drag);
        assert_eq!(drag.from, Some(CommandPoint { x: 10.0, y: 20.0 }));
        assert_eq!(drag.to, Some(CommandPoint { x: 30.0, y: 40.0 }));

        let hangup: CommandBody = serde_json::from_str(r#"{"type":"computer.hangup"}"#).unwrap();
        assert_eq!(hangup.kind, CommandKind::Hangup);

        let task: CommandBody = serde_json::from_str(r#"{"type":"computer.task.activate","task_id":42}"#).unwrap();
        assert_eq!(task.kind, CommandKind::TaskActivate);
        assert_eq!(task.task_id.as_deref(), Some("42"));

        let wait: CommandBody = serde_json::from_str(r#"{"type":"computer.wait","timestamp":1234.5}"#).unwrap();
        assert_eq!(wait.kind, CommandKind::Wait);
        assert_eq!(wait.timestamp, Some(1235));

        let label: CommandBody = serde_json::from_str(
            r#"{"type":"computer.label","at":{"at":[100,200]},"text":"hi","style":{"fill":true,"width":"medium","text_style":{"size":14}}}"#,
        )
        .unwrap();
        assert_eq!(label.kind, CommandKind::Label);
        assert_eq!(label.at, Some(CommandPoint { x: 100.0, y: 200.0 }));
        assert_eq!(label.text.as_deref(), Some("hi"));
        assert_eq!(label.style.as_ref().unwrap().fill.as_deref(), Some("true"));
        assert_eq!(label.style.as_ref().unwrap().width, None);

        assert!(
            serde_json::from_str::<CommandBody>(r#"{"type":"drag","from":{"x":"bad","y":20},"to":[30,40]}"#).is_err()
        );
        assert!(
            serde_json::from_str::<CommandBody>(
                r#"{"type":"computer.click","x":{"absolute":100},"y":{"relative":10}}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<CommandBody>(
                r#"{"type":"computer.move","relative":false,"x":{"relative":10},"y":{"relative":10}}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<CommandBody>(
                r#"{"type":"computer.move","absolute":true,"x":{"relative":10},"y":{"relative":10}}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<CommandBody>(
                r#"{"type":"computer.move","x":{"absolute":10,"relative":5},"y":{"absolute":20}}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<CommandBody>(r#"{"type":"computer.sleep","ms":-5}"#).is_err());
        assert!(serde_json::from_str::<CommandBody>(r#"{"type":"computer.wait","timestamp":-1.5}"#).is_err());
        assert!(
            serde_json::from_str::<CommandBody>(r#"{"type":"computer.ink","tool":"invalid_tool","points":[[1,2]]}"#)
                .is_err()
        );
        assert!(
            serde_json::from_str::<CommandBody>(
                r#"{"type":"computer.ink","tool":"pen","gesture":"invalid_gesture","points":[[1,2]]}"#
            )
            .is_err()
        );
        let ink_default_gesture: CommandBody =
            serde_json::from_str(r#"{"type":"computer.ink","tool":"pen","points":[[1,2]]}"#).unwrap();
        assert_eq!(ink_default_gesture.ink.as_ref().unwrap().tool, InkTool::Pen);
        assert_eq!(ink_default_gesture.ink.as_ref().unwrap().gesture, InkGesture::Stroke);
    }
}
