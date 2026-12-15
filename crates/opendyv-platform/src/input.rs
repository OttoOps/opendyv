use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use opendyv_protocol::{CommandBody, CommandExecutionResult, CommandKind, CommandTiming};

use crate::display::DisplayInfo;
use crate::overlay::OverlayState;
use crate::{DisplayServer, PlatformError, detect_display_server};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputBackendKind {
    Enigo,
    LinuxYdotool,
    LinuxXdotool,
    LinuxPerfuncted,
    DryRun,
}

pub(crate) type CommandCancellation<'a> = Option<&'a tokio::sync::watch::Receiver<bool>>;

pub(crate) async fn wait_for_command_cancellation(cancellation: CommandCancellation<'_>) {
    match cancellation {
        Some(cancellation) => {
            let _ = cancellation.clone().wait_for(|cancelled| *cancelled).await;
        }
        None => std::future::pending().await,
    }
}

pub fn detect_input_backend(server: DisplayServer) -> InputBackendKind {
    if cfg!(target_os = "linux") && std::env::var("OPENDYV_INPUT_BACKEND").as_deref() == Ok("perfuncted") {
        return InputBackendKind::LinuxPerfuncted;
    }
    match server {
        DisplayServer::Wayland => {
            if command_exists("ydotool") {
                InputBackendKind::LinuxYdotool
            } else {
                InputBackendKind::Enigo
            }
        }
        DisplayServer::X11 => InputBackendKind::Enigo,
        DisplayServer::Windows | DisplayServer::MacOS => InputBackendKind::Enigo,
        DisplayServer::Headless => InputBackendKind::DryRun,
    }
}

fn command_exists(name: &str) -> bool {
    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path) {
            if dir.join(name).is_file() {
                return true;
            }
        }
    }
    false
}

#[derive(Debug, Clone)]
pub struct ExecutorConfig {
    pub dry_run: bool,
    pub display: DisplayInfo,
    pub force_backend: Option<InputBackendKind>,
}

/// Executes `Skydive` desktop & overlay commands across Linux (Wayland/X11), Windows, and macOS.
pub struct DesktopCommandExecutor {
    config: ExecutorConfig,
    backend: InputBackendKind,
    enigo: Option<Mutex<Enigo>>,
    #[cfg(target_os = "linux")]
    perfuncted: Option<crate::perfuncted::Perfuncted>,
    overlay: Arc<OverlayState>,
}

impl DesktopCommandExecutor {
    pub fn new(config: ExecutorConfig, overlay: Arc<OverlayState>) -> Result<Self, PlatformError> {
        let server = detect_display_server();
        let backend = if config.dry_run {
            InputBackendKind::DryRun
        } else {
            config.force_backend.unwrap_or_else(|| detect_input_backend(server))
        };

        #[cfg(target_os = "linux")]
        let perfuncted = (backend == InputBackendKind::LinuxPerfuncted)
            .then(|| crate::perfuncted::Perfuncted::new(server))
            .transpose()?;
        #[cfg(not(target_os = "linux"))]
        if backend == InputBackendKind::LinuxPerfuncted {
            return Err(PlatformError::Input("Perfuncted requires Linux".into()));
        }

        let enigo = if backend == InputBackendKind::Enigo {
            match Enigo::new(&Settings::default()) {
                Ok(e) => Some(Mutex::new(e)),
                Err(err) => {
                    warn!("Could not initialize Enigo ({err}); falling back to dry-run/CLI input");
                    None
                }
            }
        } else {
            None
        };

        Ok(Self {
            config,
            backend,
            enigo,
            #[cfg(target_os = "linux")]
            perfuncted,
            overlay,
        })
    }

    pub fn backend(&self) -> InputBackendKind {
        self.backend
    }

    pub async fn cancel_owned_input(&self) {
        #[cfg(target_os = "linux")]
        if let Some(perfuncted) = &self.perfuncted {
            perfuncted.cancel().await;
        }
    }

    pub async fn execute(&self, command_id: &str, cmd: &CommandBody) -> CommandExecutionResult {
        self.execute_cancellable(command_id, cmd, None).await
    }

    pub async fn execute_cancellable(
        &self,
        command_id: &str,
        cmd: &CommandBody,
        cancellation: Option<&tokio::sync::watch::Receiver<bool>>,
    ) -> CommandExecutionResult {
        let started = Instant::now();
        let res = self.execute_inner(cmd, cancellation).await;
        let elapsed_ms = started.elapsed().as_millis() as u64;

        match res {
            Ok(output) => CommandExecutionResult {
                command_id: command_id.to_string(),
                ok: true,
                error: None,
                output,
                timing: Some(CommandTiming {
                    command_id: command_id.to_string(),
                    input_video_capture_ntp_ms: None,
                    capture_to_ready_ms: None,
                    ready_to_start_ms: 0,
                    execution_ms: elapsed_ms,
                }),
            },
            Err(err) => CommandExecutionResult {
                command_id: command_id.to_string(),
                ok: false,
                error: Some(err.to_string()),
                output: None,
                timing: Some(CommandTiming {
                    command_id: command_id.to_string(),
                    input_video_capture_ntp_ms: None,
                    capture_to_ready_ms: None,
                    ready_to_start_ms: 0,
                    execution_ms: elapsed_ms,
                }),
            },
        }
    }

    async fn execute_inner(
        &self,
        cmd: &CommandBody,
        cancellation: Option<&tokio::sync::watch::Receiver<bool>>,
    ) -> Result<Option<String>, PlatformError> {
        debug!("Executing Skydive command ({:?}): {:?}", self.backend, cmd.kind);

        // Overlay / annotation commands are handled in-process across all platforms.
        match &cmd.kind {
            CommandKind::ClearAnnotations => {
                self.overlay.clear();
                return Ok(None);
            }
            CommandKind::Box
            | CommandKind::Rect
            | CommandKind::Fill
            | CommandKind::Circle
            | CommandKind::Line
            | CommandKind::Polyline
            | CommandKind::Label
            | CommandKind::Ink
            | CommandKind::Platter
            | CommandKind::Arc
            | CommandKind::Angle => {
                self.overlay.apply_command(cmd);
                return Ok(None);
            }
            CommandKind::Sleep => {
                let ms = cmd.ms.unwrap_or(100).min(10_000);
                let sleep = tokio::time::sleep(Duration::from_millis(ms));
                if self.backend == InputBackendKind::LinuxPerfuncted {
                    tokio::select! {
                        biased;
                        _ = wait_for_command_cancellation(cancellation) => {
                            self.cancel_owned_input().await;
                            return Err(PlatformError::Input("input command cancelled".into()));
                        }
                        _ = tokio::signal::ctrl_c() => {
                            self.cancel_owned_input().await;
                            return Err(PlatformError::Input("input session interrupted".into()));
                        }
                        _ = sleep => {}
                    }
                } else {
                    sleep.await;
                }
                return Ok(None);
            }
            CommandKind::Stop | CommandKind::Hangup => {
                self.cancel_owned_input().await;
                info!("Received {:?} command", cmd.kind);
                return Ok(Some(format!("{:?}", cmd.kind)));
            }
            CommandKind::Confirm => {
                return Ok(Some("confirmation_requested".into()));
            }
            CommandKind::CancelConfirmation => {
                self.cancel_owned_input().await;
                return Ok(Some("confirmation_cancelled".into()));
            }
            CommandKind::Inspect => {
                return Ok(Some(format!(
                    "display={}x{} os={}",
                    self.config.display.width,
                    self.config.display.height,
                    std::env::consts::OS
                )));
            }
            _ => {}
        }

        if self.backend == InputBackendKind::DryRun {
            info!("[dry-run] would execute {:?}", cmd.kind);
            return Ok(Some("dry-run".into()));
        }

        #[cfg(target_os = "linux")]
        if let Some(perfuncted) = &self.perfuncted {
            return perfuncted.execute(&self.config.display, cmd, cancellation).await;
        }

        if self.backend == InputBackendKind::LinuxYdotool {
            return self.execute_ydotool(cmd);
        }

        let enigo_mutex =
            self.enigo.as_ref().ok_or_else(|| PlatformError::Input("input backend unavailable".into()))?;
        let mut enigo = enigo_mutex.lock().map_err(|_| PlatformError::Input("input lock poisoned".into()))?;

        match &cmd.kind {
            CommandKind::Move => {
                let (x, y) = self.resolve_xy(cmd)?;
                let coord = if cmd.relative == Some(true) { Coordinate::Rel } else { Coordinate::Abs };
                enigo.move_mouse(x, y, coord).map_err(|e| PlatformError::Input(e.to_string()))?;
            }
            CommandKind::Click => {
                if cmd.x.is_some() && cmd.y.is_some() {
                    let (x, y) = self.resolve_xy(cmd)?;
                    enigo.move_mouse(x, y, Coordinate::Abs).map_err(|e| PlatformError::Input(e.to_string()))?;
                }
                let btn = parse_mouse_button(cmd.button.as_deref());
                let count = match cmd.action.as_deref() {
                    Some("double") => 2,
                    Some("triple") => 3,
                    _ => 1,
                };
                for _ in 0..count {
                    enigo.button(btn, Direction::Click).map_err(|e| PlatformError::Input(e.to_string()))?;
                }
            }
            CommandKind::Drag => {
                let btn = parse_mouse_button(cmd.button.as_deref());
                if let Some(from) = cmd.from {
                    let (fx, fy) = self.config.display.resolve_point(from.x, from.y, None);
                    enigo.move_mouse(fx, fy, Coordinate::Abs).map_err(|e| PlatformError::Input(e.to_string()))?;
                }
                enigo.button(btn, Direction::Press).map_err(|e| PlatformError::Input(e.to_string()))?;
                if let Some(to) = cmd.to {
                    let (tx, ty) = self.config.display.resolve_point(to.x, to.y, None);
                    enigo.move_mouse(tx, ty, Coordinate::Abs).map_err(|e| PlatformError::Input(e.to_string()))?;
                } else if cmd.x.is_some() && cmd.y.is_some() {
                    let (tx, ty) = self.resolve_xy(cmd)?;
                    enigo.move_mouse(tx, ty, Coordinate::Abs).map_err(|e| PlatformError::Input(e.to_string()))?;
                }
                enigo.button(btn, Direction::Release).map_err(|e| PlatformError::Input(e.to_string()))?;
            }
            CommandKind::Scroll => {
                let dy = cmd.dy.unwrap_or(0.0).round() as i32;
                let dx = cmd.dx.unwrap_or(0.0).round() as i32;
                if dy != 0 {
                    enigo.scroll(dy, Axis::Vertical).map_err(|e| PlatformError::Input(e.to_string()))?;
                }
                if dx != 0 {
                    enigo.scroll(dx, Axis::Horizontal).map_err(|e| PlatformError::Input(e.to_string()))?;
                }
            }
            CommandKind::Text => {
                let text = cmd.text.as_deref().unwrap_or("");
                enigo.text(text).map_err(|e| PlatformError::Input(e.to_string()))?;
            }
            CommandKind::Press => {
                let key_name = cmd
                    .key
                    .as_deref()
                    .or(cmd.character.as_deref())
                    .ok_or_else(|| PlatformError::Input("missing key in press command".into()))?;
                let key = parse_key(key_name)?;
                enigo.key(key, Direction::Click).map_err(|e| PlatformError::Input(e.to_string()))?;
            }
            CommandKind::Hold => {
                if let Some(btn_name) = cmd.button.as_deref() {
                    enigo
                        .button(parse_mouse_button(Some(btn_name)), Direction::Press)
                        .map_err(|e| PlatformError::Input(e.to_string()))?;
                } else if let Some(key_name) = cmd.key.as_deref() {
                    let key = parse_key(key_name)?;
                    enigo.key(key, Direction::Press).map_err(|e| PlatformError::Input(e.to_string()))?;
                }
            }
            CommandKind::Release => {
                // Release common modifiers and mouse buttons to clear all holds cleanly.
                for btn in [Button::Left, Button::Right, Button::Middle] {
                    let _ = enigo.button(btn, Direction::Release);
                }
                for key in [Key::Control, Key::Shift, Key::Alt, Key::Meta] {
                    let _ = enigo.key(key, Direction::Release);
                }
            }
            CommandKind::Hotkey => {
                let seq = cmd
                    .name
                    .as_deref()
                    .or(cmd.key.as_deref())
                    .ok_or_else(|| PlatformError::Input("missing hotkey sequence".into()))?;
                let parts: Vec<Key> = seq.split('+').map(|p| parse_key(p.trim())).collect::<Result<Vec<_>, _>>()?;
                if parts.is_empty() {
                    return Err(PlatformError::Input("empty hotkey".into()));
                }
                for k in &parts[..parts.len() - 1] {
                    enigo.key(*k, Direction::Press).map_err(|e| PlatformError::Input(e.to_string()))?;
                }
                enigo.key(*parts.last().unwrap(), Direction::Click).map_err(|e| PlatformError::Input(e.to_string()))?;
                for k in parts[..parts.len() - 1].iter().rev() {
                    let _ = enigo.key(*k, Direction::Release);
                }
            }
            other => {
                debug!("Ignoring unhandled non-input command: {other:?}");
            }
        }
        Ok(None)
    }

    /// Wayland input injection via `ydotool` (backed by `/dev/uinput`).
    fn execute_ydotool(&self, cmd: &CommandBody) -> Result<Option<String>, PlatformError> {
        let mut args: Vec<String> = Vec::new();
        match &cmd.kind {
            CommandKind::Move => {
                let (x, y) = self.resolve_xy(cmd)?;
                args.extend(["mousemove".into(), "--absolute".into(), x.to_string(), y.to_string()]);
            }
            CommandKind::Click => {
                if cmd.x.is_some() && cmd.y.is_some() {
                    let (x, y) = self.resolve_xy(cmd)?;
                    run_ydotool(&["mousemove", "--absolute", &x.to_string(), &y.to_string()])?;
                }
                let code = match cmd.button.as_deref() {
                    Some("right") => "0xC1",
                    Some("middle") => "0xC2",
                    _ => "0xC0",
                };
                args.extend(["click".into(), code.into()]);
            }
            CommandKind::Text => {
                let text = cmd.text.as_deref().unwrap_or("");
                args.extend(["type".into(), "--".into(), text.into()]);
            }
            CommandKind::Scroll => {
                let dy = cmd.dy.unwrap_or(0.0).round() as i32;
                let dx = cmd.dx.unwrap_or(0.0).round() as i32;
                args.extend(["mousemove".into(), "--wheel".into(), dx.to_string(), dy.to_string()]);
            }
            _ => {
                warn!("ydotool fallback does not yet map {:?}", cmd.kind);
                return Ok(None);
            }
        }
        let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        run_ydotool(&arg_refs)?;
        Ok(None)
    }

    fn resolve_xy(&self, cmd: &CommandBody) -> Result<(i32, i32), PlatformError> {
        let x = cmd.x.ok_or_else(|| PlatformError::Input("missing x coordinate".into()))?;
        let y = cmd.y.ok_or_else(|| PlatformError::Input("missing y coordinate".into()))?;
        if cmd.relative == Some(true) {
            return Ok((x.round() as i32, y.round() as i32));
        }
        Ok(self.config.display.resolve_point(x, y, None))
    }
}

fn run_ydotool(args: &[&str]) -> Result<(), PlatformError> {
    let status = Command::new("ydotool")
        .args(args)
        .status()
        .map_err(|e| PlatformError::Input(format!("failed to invoke ydotool: {e}")))?;
    if !status.success() {
        return Err(PlatformError::Input(format!("ydotool exited with status {status}")));
    }
    Ok(())
}

fn parse_mouse_button(name: Option<&str>) -> Button {
    match name.map(|s| s.to_lowercase()).as_deref() {
        Some("right") => Button::Right,
        Some("middle") => Button::Middle,
        _ => Button::Left,
    }
}

/// Maps Skydive key names (including cross-platform `cmd`/`super`/`ctrl` translation).
fn parse_key(name: &str) -> Result<Key, PlatformError> {
    let lower = name.trim().to_lowercase();
    let key = match lower.as_str() {
        "return" | "enter" => Key::Return,
        "tab" => Key::Tab,
        "space" => Key::Space,
        "backspace" | "delete" => Key::Backspace,
        "escape" | "esc" => Key::Escape,
        "up" | "arrowup" => Key::UpArrow,
        "down" | "arrowdown" => Key::DownArrow,
        "left" | "arrowleft" => Key::LeftArrow,
        "right" | "arrowright" => Key::RightArrow,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        "shift" => Key::Shift,
        "ctrl" | "control" => Key::Control,
        "alt" | "option" => Key::Alt,
        // On Linux & Windows, map macOS-centric `cmd`/`command` shortcuts to Control when appropriate,
        // while keeping explicit `super`/`meta`/`win` as Meta.
        "cmd" | "command" => {
            if cfg!(target_os = "macos") {
                Key::Meta
            } else {
                Key::Control
            }
        }
        "super" | "meta" | "win" => Key::Meta,
        "f1" => Key::F1,
        "f2" => Key::F2,
        "f3" => Key::F3,
        "f4" => Key::F4,
        "f5" => Key::F5,
        "f6" => Key::F6,
        "f7" => Key::F7,
        "f8" => Key::F8,
        "f9" => Key::F9,
        "f10" => Key::F10,
        "f11" => Key::F11,
        "f12" => Key::F12,
        s if s.chars().count() == 1 => Key::Unicode(s.chars().next().unwrap()),
        other => {
            return Err(PlatformError::Input(format!("Unsupported Skydive key: {other}")));
        }
    };
    Ok(key)
}
