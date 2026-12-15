use serde::{Deserialize, Serialize};
use winit::event::{ElementState, MouseButton, MouseScrollDelta};
use winit::keyboard::{Key, ModifiersState, NativeKey, NativeKeyCode, PhysicalKey};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub t_us: u64,
    #[serde(flatten)]
    pub event: Event,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    Presented { width: u32, height: u32, scale: f64 },
    Enter { x: f64, y: f64 },
    Motion { x: f64, y: f64 },
    Button { button: Button, pressed: bool, x: Option<f64>, y: Option<f64> },
    Scroll { unit: ScrollUnit, dx: f64, dy: f64, x: Option<f64>, y: Option<f64> },
    Key { key: String, code: String, text: Option<String>, pressed: bool, repeat: bool },
    Modifiers(Modifiers),
    Marker { id: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
    Other(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollUnit {
    Line,
    Pixel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    #[serde(rename = "super")]
    pub super_key: bool,
}

impl Record {
    pub fn to_line(&self) -> String {
        let mut line = serde_json::to_string(self).expect("a record always serializes");
        line.push('\n');
        line
    }

    pub fn parse_line(line: &str) -> serde_json::Result<Self> {
        serde_json::from_str(line)
    }
}

impl From<MouseButton> for Button {
    fn from(button: MouseButton) -> Self {
        match button {
            MouseButton::Left => Button::Left,
            MouseButton::Right => Button::Right,
            MouseButton::Middle => Button::Middle,
            MouseButton::Back => Button::Back,
            MouseButton::Forward => Button::Forward,
            MouseButton::Other(code) => Button::Other(code),
        }
    }
}

impl From<ModifiersState> for Modifiers {
    fn from(state: ModifiersState) -> Self {
        Self { shift: state.shift_key(), ctrl: state.control_key(), alt: state.alt_key(), super_key: state.super_key() }
    }
}

pub fn pressed(state: ElementState) -> bool {
    state == ElementState::Pressed
}

pub fn scroll(delta: MouseScrollDelta, cursor: Option<(f64, f64)>) -> Event {
    let (x, y) = cursor.unzip();
    let (unit, dx, dy) = match delta {
        MouseScrollDelta::LineDelta(dx, dy) => (ScrollUnit::Line, dx.into(), dy.into()),
        MouseScrollDelta::PixelDelta(delta) => (ScrollUnit::Pixel, delta.x, delta.y),
    };
    Event::Scroll { unit, dx, dy, x, y }
}

#[derive(Debug, Default)]
pub struct WheelButtons {
    release_pending: bool,
}

impl WheelButtons {
    pub fn raw_button(&mut self, button: u32, pressed: bool) {
        if (4..=7).contains(&button) {
            self.release_pending = !pressed;
        }
    }

    pub fn keep(&mut self, delta: MouseScrollDelta) -> bool {
        let one_step = matches!(
            delta,
            MouseScrollDelta::LineDelta(0.0, 1.0 | -1.0) | MouseScrollDelta::LineDelta(1.0 | -1.0, 0.0)
        );
        !(one_step && std::mem::take(&mut self.release_pending))
    }
}

pub fn key_name(key: &Key) -> String {
    match key {
        Key::Named(named) => format!("{named:?}"),
        Key::Character(text) => text.to_string(),
        Key::Dead(Some(accent)) => format!("Dead({accent})"),
        Key::Dead(None) => "Dead".to_owned(),
        Key::Unidentified(native) => native_key_name(native),
    }
}

pub fn code_name(code: PhysicalKey) -> String {
    match code {
        PhysicalKey::Code(code) => format!("{code:?}"),
        PhysicalKey::Unidentified(native) => native_code_name(native),
    }
}

fn native_key_name(native: &NativeKey) -> String {
    match native {
        NativeKey::Unidentified => "Unidentified".to_owned(),
        NativeKey::Xkb(sym) => format!("Xkb({sym})"),
        other => format!("{other:?}"),
    }
}

fn native_code_name(native: NativeKeyCode) -> String {
    match native {
        NativeKeyCode::Unidentified => "Unidentified".to_owned(),
        NativeKeyCode::Xkb(code) => format!("Xkb({code})"),
        other => format!("{other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit::dpi::PhysicalPosition;
    use winit::keyboard::{KeyCode, NamedKey};

    fn line(t_us: u64, event: Event) -> String {
        Record { t_us, event }.to_line()
    }

    #[test]
    fn each_kind_serializes_to_one_json_line() {
        let cases = [
            (
                Event::Presented { width: 1280, height: 720, scale: 1.0 },
                r#"{"t_us":5,"kind":"presented","width":1280,"height":720,"scale":1.0}"#,
            ),
            (Event::Enter { x: 0.0, y: 719.0 }, r#"{"t_us":5,"kind":"enter","x":0.0,"y":719.0}"#),
            (Event::Motion { x: 640.0, y: 360.5 }, r#"{"t_us":5,"kind":"motion","x":640.0,"y":360.5}"#),
            (
                Event::Button { button: Button::Left, pressed: true, x: Some(10.0), y: Some(20.0) },
                r#"{"t_us":5,"kind":"button","button":"left","pressed":true,"x":10.0,"y":20.0}"#,
            ),
            (
                Event::Button { button: Button::Other(8), pressed: false, x: None, y: None },
                r#"{"t_us":5,"kind":"button","button":{"other":8},"pressed":false,"x":null,"y":null}"#,
            ),
            (
                Event::Scroll { unit: ScrollUnit::Line, dx: 0.0, dy: -1.0, x: Some(4.0), y: Some(8.0) },
                r#"{"t_us":5,"kind":"scroll","unit":"line","dx":0.0,"dy":-1.0,"x":4.0,"y":8.0}"#,
            ),
            (
                Event::Key {
                    key: "a".into(),
                    code: "KeyA".into(),
                    text: Some("a".into()),
                    pressed: true,
                    repeat: false,
                },
                r#"{"t_us":5,"kind":"key","key":"a","code":"KeyA","text":"a","pressed":true,"repeat":false}"#,
            ),
            (
                Event::Modifiers(Modifiers { shift: true, ctrl: false, alt: false, super_key: true }),
                r#"{"t_us":5,"kind":"modifiers","shift":true,"ctrl":false,"alt":false,"super":true}"#,
            ),
            (Event::Marker { id: 42 }, r#"{"t_us":5,"kind":"marker","id":42}"#),
        ];
        for (event, expected) in cases {
            assert_eq!(line(5, event), format!("{expected}\n"));
        }
    }

    #[test]
    fn lines_parse_back_to_the_same_record() {
        let records = [
            Record { t_us: 0, event: Event::Presented { width: 1920, height: 1080, scale: 1.25 } },
            Record { t_us: 1, event: Event::Enter { x: 0.5, y: 0.0 } },
            Record { t_us: 1, event: Event::Motion { x: 1.5, y: 2.5 } },
            Record { t_us: 2, event: Event::Button { button: Button::Middle, pressed: false, x: None, y: Some(3.0) } },
            Record { t_us: 3, event: Event::Scroll { unit: ScrollUnit::Pixel, dx: -4.0, dy: 12.5, x: None, y: None } },
            Record {
                t_us: 4,
                event: Event::Key {
                    key: "Enter".into(),
                    code: "Enter".into(),
                    text: None,
                    pressed: false,
                    repeat: true,
                },
            },
            Record {
                t_us: u64::MAX,
                event: Event::Modifiers(Modifiers { shift: false, ctrl: true, alt: true, super_key: false }),
            },
            Record { t_us: 99, event: Event::Marker { id: 7 } },
        ];
        for record in records {
            let line = record.to_line();
            assert_eq!(line.matches('\n').count(), 1);
            assert_eq!(Record::parse_line(line.trim_end()).unwrap(), record);
        }
    }

    #[test]
    fn text_with_newlines_stays_on_one_line() {
        let record = Record {
            t_us: 9,
            event: Event::Key {
                key: "\n".into(),
                code: "Enter".into(),
                text: Some("\r\n".into()),
                pressed: true,
                repeat: false,
            },
        };
        let line = record.to_line();
        assert!(line.ends_with('\n'));
        assert!(!line.trim_end_matches('\n').contains(['\n', '\r']));
        assert_eq!(Record::parse_line(&line).unwrap(), record);
    }

    #[test]
    fn unknown_kinds_are_rejected() {
        assert!(Record::parse_line(r#"{"t_us":1,"kind":"teleport","x":1.0}"#).is_err());
        assert!(Record::parse_line(r#"{"kind":"motion","x":1.0,"y":2.0}"#).is_err());
    }

    #[test]
    fn winit_buttons_map_to_record_buttons() {
        assert_eq!(Button::from(MouseButton::Left), Button::Left);
        assert_eq!(Button::from(MouseButton::Right), Button::Right);
        assert_eq!(Button::from(MouseButton::Middle), Button::Middle);
        assert_eq!(Button::from(MouseButton::Back), Button::Back);
        assert_eq!(Button::from(MouseButton::Forward), Button::Forward);
        assert_eq!(Button::from(MouseButton::Other(12)), Button::Other(12));
    }

    #[test]
    fn scroll_deltas_keep_their_unit_sign_and_pointer_position() {
        assert_eq!(
            scroll(MouseScrollDelta::LineDelta(1.0, -3.0), Some((10.0, 20.0))),
            Event::Scroll { unit: ScrollUnit::Line, dx: 1.0, dy: -3.0, x: Some(10.0), y: Some(20.0) }
        );
        assert_eq!(
            scroll(MouseScrollDelta::PixelDelta(PhysicalPosition::new(-2.5, 40.0)), None),
            Event::Scroll { unit: ScrollUnit::Pixel, dx: -2.5, dy: 40.0, x: None, y: None }
        );
    }

    #[test]
    fn x11_wheel_button_release_is_not_a_second_scroll() {
        let up = MouseScrollDelta::LineDelta(0.0, 1.0);
        let left = MouseScrollDelta::LineDelta(-1.0, 0.0);
        let mut wheel = WheelButtons::default();
        for (button, delta) in [
            (4, up),
            (5, MouseScrollDelta::LineDelta(0.0, -1.0)),
            (6, MouseScrollDelta::LineDelta(1.0, 0.0)),
            (7, left),
        ] {
            wheel.raw_button(button, true);
            assert!(wheel.keep(delta), "press of button {button}");
            wheel.raw_button(button, false);
            assert!(!wheel.keep(delta), "release of button {button}");
            assert!(wheel.keep(delta), "a later smooth scroll after button {button}");
        }
    }

    #[test]
    fn a_remapped_wheel_button_release_is_still_dropped() {
        let mut wheel = WheelButtons::default();
        let down = MouseScrollDelta::LineDelta(0.0, -1.0);
        wheel.raw_button(4, true);
        assert!(wheel.keep(down));
        wheel.raw_button(4, false);
        assert!(!wheel.keep(down));
        assert!(wheel.keep(down));
    }

    #[test]
    fn scrolls_without_raw_wheel_buttons_are_all_kept() {
        let mut wheel = WheelButtons::default();
        assert!(wheel.keep(MouseScrollDelta::LineDelta(0.0, 1.0)));
        assert!(wheel.keep(MouseScrollDelta::LineDelta(0.0, 1.0)));
        wheel.raw_button(1, false);
        wheel.raw_button(3, false);
        wheel.raw_button(8, false);
        assert!(wheel.keep(MouseScrollDelta::LineDelta(0.0, -1.0)));
        assert!(wheel.keep(MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, 1.0))));
        wheel.raw_button(4, false);
        assert!(wheel.keep(MouseScrollDelta::LineDelta(0.0, 2.0)));
        assert!(wheel.keep(MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, 1.0))));
        assert!(!wheel.keep(MouseScrollDelta::LineDelta(0.0, -1.0)));
        assert!(wheel.keep(MouseScrollDelta::LineDelta(0.0, 1.0)));
    }

    #[test]
    fn keys_use_winit_names() {
        assert_eq!(key_name(&Key::Character("a".into())), "a");
        assert_eq!(key_name(&Key::Named(NamedKey::Enter)), "Enter");
        assert_eq!(key_name(&Key::Named(NamedKey::Control)), "Control");
        assert_eq!(key_name(&Key::Dead(Some('`'))), "Dead(`)");
        assert_eq!(key_name(&Key::Dead(None)), "Dead");
        assert_eq!(key_name(&Key::Unidentified(NativeKey::Xkb(0x1008ff13))), "Xkb(269025043)");
        assert_eq!(code_name(PhysicalKey::Code(KeyCode::KeyA)), "KeyA");
        assert_eq!(code_name(PhysicalKey::Code(KeyCode::ControlLeft)), "ControlLeft");
        assert_eq!(code_name(PhysicalKey::Unidentified(NativeKeyCode::Xkb(191))), "Xkb(191)");
    }

    #[test]
    fn modifiers_map_each_flag() {
        let state = ModifiersState::SHIFT | ModifiersState::SUPER;
        assert_eq!(Modifiers::from(state), Modifiers { shift: true, ctrl: false, alt: false, super_key: true });
        assert_eq!(
            Modifiers::from(ModifiersState::CONTROL | ModifiersState::ALT),
            Modifiers { shift: false, ctrl: true, alt: true, super_key: false }
        );
    }
}
