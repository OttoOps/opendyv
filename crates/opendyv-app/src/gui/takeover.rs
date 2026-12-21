use eframe::egui::{self, Event, Key, Modifiers, MouseWheelUnit, PointerButton, Pos2, Vec2};

use super::app_picker::GhostPreviewTarget;
use crate::runner::ghost_control::{self, Controller, GhostControl, Input, Mode, PointerAction, Request};

pub(super) struct Takeover {
    control: Controller,
    events: Vec<Event>,
    held: Held,
}

#[derive(Default)]
struct Held {
    pointer: Option<Pos2>,
    buttons: [bool; 3],
    super_keys: [bool; 2],
    modifiers: Modifiers,
    wheel: Vec2,
}

impl Takeover {
    pub fn new() -> (Self, GhostControl) {
        let (control, runner) = ghost_control::channel();
        (Self { control, events: Vec::new(), held: Held::default() }, runner)
    }

    pub fn active(&self) -> bool {
        *self.control.request.borrow() != Request::Watch || !matches!(*self.control.mode.borrow(), Mode::Watching)
    }

    fn request(&mut self, request: Request) {
        self.events.clear();
        self.held = Held::default();
        self.control.mode.mark_unchanged();
        self.control.request.send_replace(request);
    }

    pub fn pause(&mut self) {
        if *self.control.request.borrow() == Request::Drive {
            self.request(Request::Pause);
        }
    }

    pub fn toolbar(&mut self, ui: &mut egui::Ui, enabled: bool) {
        let request = *self.control.request.borrow();
        let driving = matches!(*self.control.mode.borrow(), Mode::Driving(_));
        let label = match request {
            Request::Watch if self.active() => {
                ui.label("Handing back…");
                return;
            }
            Request::Watch => "Take over",
            Request::Drive if !driving => {
                ui.label("Taking over…");
                return;
            }
            Request::Drive => "Hand back",
            Request::Pause => {
                if ui
                    .add_enabled(
                        enabled && matches!(*self.control.mode.borrow(), Mode::Paused),
                        egui::Button::new("Resume control").small(),
                    )
                    .clicked()
                {
                    self.request(Request::Drive);
                }
                "Hand back"
            }
        };
        if ui
            .add_enabled(enabled || self.active(), egui::Button::new(label).small())
            .on_disabled_hover_text("Take over needs a live full desktop. Close dialogs and exit any lens or picker.")
            .clicked()
        {
            self.request(if request == Request::Watch { Request::Drive } else { Request::Watch });
        }
    }

    pub fn capture(&mut self, ctx: &egui::Context) {
        if self.control.mode.has_changed().unwrap_or(false)
            && matches!(*self.control.mode.borrow_and_update(), Mode::Paused)
        {
            self.pause();
        }
        if *self.control.request.borrow() != Request::Drive {
            return;
        }
        ctx.memory_mut(|memory| {
            if let Some(id) = memory.focused() {
                memory.surrender_focus(id);
            }
        });
        let driving = matches!(*self.control.mode.borrow(), Mode::Driving(_));
        ctx.input_mut(|input| {
            input.events.retain(|event| {
                let keyboard = matches!(event, Event::Key { .. } | Event::ModifiersChanged(_));
                if driving
                    && (keyboard
                        || matches!(
                            event,
                            Event::PointerMoved(_)
                                | Event::PointerButton { .. }
                                | Event::PointerGone
                                | Event::MouseWheel { .. }
                        ))
                {
                    self.events.push(event.clone());
                }
                !keyboard
                    && !matches!(
                        event,
                        Event::Text(_)
                            | Event::Paste(_)
                            | Event::PasteImage(_)
                            | Event::Copy
                            | Event::Cut
                            | Event::MiddleClickPaste { .. }
                            | Event::Ime(_)
                    )
            });
        });
    }

    pub fn forward(&mut self, target: GhostPreviewTarget) {
        if self.events.is_empty() {
            return;
        }
        let mut batch = Vec::new();
        for event in self.events.drain(..) {
            self.held.translate(event, target, &mut batch);
        }
        if !batch.is_empty()
            && let Mode::Driving(tx) = &*self.control.mode.borrow()
            && tx.try_send(batch).is_err()
        {
            self.control.request.send_replace(Request::Pause);
            self.held = Held::default();
        }
    }
}

impl Held {
    fn modifiers(&mut self, next: Modifiers, batch: &mut Vec<Input>) {
        for (name, old, new) in [
            ("shift", self.modifiers.shift, next.shift),
            ("ctrl", self.modifiers.ctrl, next.ctrl),
            ("alt", self.modifiers.alt, next.alt),
        ] {
            if old != new {
                batch.push(Input::Key(name, new));
            }
        }
        self.modifiers = next;
    }

    fn translate(&mut self, event: Event, target: GhostPreviewTarget, batch: &mut Vec<Input>) {
        let GhostPreviewTarget { canvas, display } = target;
        let position = |pos: Pos2| {
            canvas.contains(pos).then(|| {
                let pixel = ((pos - canvas.min) / canvas.size() * display).min(display - Vec2::splat(1.0));
                (pixel.x as i32, pixel.y as i32)
            })
        };
        match event {
            Event::PointerMoved(pos) => {
                self.pointer = Some(pos);
                if let Some((x, y)) = position(pos) {
                    batch.push(Input::Pointer(x, y, PointerAction::Move));
                }
            }
            Event::PointerButton { pos, button, pressed, modifiers } => {
                self.pointer = Some(pos);
                let Some((index, name)) = button_name(button) else { return };
                if self.buttons[index] == pressed {
                    return;
                }
                if let Some((x, y)) = position(pos) {
                    self.modifiers(modifiers, batch);
                    let action = if pressed { PointerAction::Press(name) } else { PointerAction::Move };
                    batch.push(Input::Pointer(x, y, action));
                } else if pressed {
                    return;
                }
                self.buttons[index] = pressed;
                if !pressed {
                    batch.push(Input::Release(name));
                }
            }
            Event::PointerGone => {
                self.pointer = None;
                for (index, name) in ["left", "right", "middle"].into_iter().enumerate() {
                    if std::mem::take(&mut self.buttons[index]) {
                        batch.push(Input::Release(name));
                    }
                }
            }
            Event::MouseWheel { unit, delta, modifiers, .. } => {
                let Some((x, y)) = self.pointer.and_then(position) else { return };
                self.modifiers(modifiers, batch);
                self.wheel -= delta
                    * match unit {
                        MouseWheelUnit::Point => 1.0 / 32.0,
                        MouseWheelUnit::Line => 1.0,
                        MouseWheelUnit::Page => 10.0,
                    };
                let (dx, dy) = (self.wheel.x as i32, self.wheel.y as i32);
                if dx != 0 || dy != 0 {
                    self.wheel -= egui::vec2(dx as f32, dy as f32);
                    batch.push(Input::Pointer(x, y, PointerAction::Scroll(dx.clamp(-100, 100), dy.clamp(-100, 100))));
                }
            }
            Event::ModifiersChanged(modifiers) => self.modifiers(modifiers, batch),
            Event::Key { key, physical_key, pressed, repeat: false, modifiers } => {
                let key = physical_key.unwrap_or(key);
                self.modifiers(modifiers, batch);
                if matches!(key, Key::SuperLeft | Key::SuperRight) {
                    let was_down = self.super_keys.contains(&true);
                    self.super_keys[usize::from(key == Key::SuperRight)] = pressed;
                    if self.super_keys.contains(&true) != was_down {
                        batch.push(Input::Key("super", pressed));
                    }
                } else if let Some(name) = key_name(key) {
                    batch.push(Input::Key(name, pressed));
                }
            }
            _ => {}
        }
    }
}

fn button_name(button: PointerButton) -> Option<(usize, &'static str)> {
    match button {
        PointerButton::Primary => Some((0, "left")),
        PointerButton::Secondary => Some((1, "right")),
        PointerButton::Middle => Some((2, "middle")),
        _ => None,
    }
}

fn key_name(key: Key) -> Option<&'static str> {
    Some(match key {
        Key::Escape | Key::Copy | Key::Cut | Key::Paste => return None,
        Key::Quote => "'",
        Key::Minus => "-",
        Key::ArrowUp
        | Key::ArrowDown
        | Key::ArrowLeft
        | Key::ArrowRight
        | Key::Enter
        | Key::Tab
        | Key::Backspace
        | Key::Space
        | Key::Insert
        | Key::Delete
        | Key::PageUp
        | Key::PageDown
        | Key::Home
        | Key::End
        | Key::CapsLock
        | Key::PrintScreen
        | Key::Menu
        | Key::F1
        | Key::F2
        | Key::F3
        | Key::F4
        | Key::F5
        | Key::F6
        | Key::F7
        | Key::F8
        | Key::F9
        | Key::F10
        | Key::F11
        | Key::F12 => key.name(),
        key if key.symbol_or_name().len() == 1 => key.symbol_or_name(),
        _ => return None,
    })
}

#[cfg(test)]
mod tests;
