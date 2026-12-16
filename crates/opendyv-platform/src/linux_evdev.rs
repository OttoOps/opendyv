//! Shared Linux `input-event-codes.h` evdev keycode and mouse button mappings
//! used by the Wayland `ydotool` driver and the Portal/EIS keymap fallback.

#[cfg(target_os = "linux")]
use enigo::Button;
use enigo::Key;

use crate::PlatformError;

// Linux evdev mouse button codes (`linux/input-event-codes.h`).
#[cfg(target_os = "linux")]
pub(crate) const BTN_LEFT: u32 = 0x110;
#[cfg(target_os = "linux")]
pub(crate) const BTN_RIGHT: u32 = 0x111;
#[cfg(target_os = "linux")]
pub(crate) const BTN_MIDDLE: u32 = 0x112;

// Linux evdev keyboard codes (`linux/input-event-codes.h`).
pub(crate) const KEY_ESC: u32 = 1;
pub(crate) const KEY_1: u32 = 2;
pub(crate) const KEY_2: u32 = 3;
pub(crate) const KEY_3: u32 = 4;
pub(crate) const KEY_4: u32 = 5;
pub(crate) const KEY_5: u32 = 6;
pub(crate) const KEY_6: u32 = 7;
pub(crate) const KEY_7: u32 = 8;
pub(crate) const KEY_8: u32 = 9;
pub(crate) const KEY_9: u32 = 10;
pub(crate) const KEY_0: u32 = 11;
pub(crate) const KEY_MINUS: u32 = 12;
pub(crate) const KEY_EQUAL: u32 = 13;
pub(crate) const KEY_BACKSPACE: u32 = 14;
pub(crate) const KEY_TAB: u32 = 15;
pub(crate) const KEY_Q: u32 = 16;
pub(crate) const KEY_W: u32 = 17;
pub(crate) const KEY_E: u32 = 18;
pub(crate) const KEY_R: u32 = 19;
pub(crate) const KEY_T: u32 = 20;
pub(crate) const KEY_Y: u32 = 21;
pub(crate) const KEY_U: u32 = 22;
pub(crate) const KEY_I: u32 = 23;
pub(crate) const KEY_O: u32 = 24;
pub(crate) const KEY_P: u32 = 25;
pub(crate) const KEY_LEFTBRACE: u32 = 26;
pub(crate) const KEY_RIGHTBRACE: u32 = 27;
pub(crate) const KEY_ENTER: u32 = 28;
pub(crate) const KEY_LEFTCTRL: u32 = 29;
pub(crate) const KEY_A: u32 = 30;
pub(crate) const KEY_S: u32 = 31;
pub(crate) const KEY_D: u32 = 32;
pub(crate) const KEY_F: u32 = 33;
pub(crate) const KEY_G: u32 = 34;
pub(crate) const KEY_H: u32 = 35;
pub(crate) const KEY_J: u32 = 36;
pub(crate) const KEY_K: u32 = 37;
pub(crate) const KEY_L: u32 = 38;
pub(crate) const KEY_SEMICOLON: u32 = 39;
pub(crate) const KEY_APOSTROPHE: u32 = 40;
pub(crate) const KEY_GRAVE: u32 = 41;
pub(crate) const KEY_LEFTSHIFT: u32 = 42;
pub(crate) const KEY_BACKSLASH: u32 = 43;
pub(crate) const KEY_Z: u32 = 44;
pub(crate) const KEY_X: u32 = 45;
pub(crate) const KEY_C: u32 = 46;
pub(crate) const KEY_V: u32 = 47;
pub(crate) const KEY_B: u32 = 48;
pub(crate) const KEY_N: u32 = 49;
pub(crate) const KEY_M: u32 = 50;
pub(crate) const KEY_COMMA: u32 = 51;
pub(crate) const KEY_DOT: u32 = 52;
pub(crate) const KEY_SLASH: u32 = 53;
pub(crate) const KEY_LEFTALT: u32 = 56;
pub(crate) const KEY_SPACE: u32 = 57;
pub(crate) const KEY_CAPSLOCK: u32 = 58;
pub(crate) const KEY_F1: u32 = 59;
pub(crate) const KEY_F2: u32 = 60;
pub(crate) const KEY_F3: u32 = 61;
pub(crate) const KEY_F4: u32 = 62;
pub(crate) const KEY_F5: u32 = 63;
pub(crate) const KEY_F6: u32 = 64;
pub(crate) const KEY_F7: u32 = 65;
pub(crate) const KEY_F8: u32 = 66;
pub(crate) const KEY_F9: u32 = 67;
pub(crate) const KEY_F10: u32 = 68;
pub(crate) const KEY_F11: u32 = 87;
pub(crate) const KEY_F12: u32 = 88;
#[cfg(not(target_os = "macos"))]
pub(crate) const KEY_SYSRQ: u32 = 99;
pub(crate) const KEY_HOME: u32 = 102;
pub(crate) const KEY_UP: u32 = 103;
pub(crate) const KEY_PAGEUP: u32 = 104;
pub(crate) const KEY_LEFT: u32 = 105;
pub(crate) const KEY_RIGHT: u32 = 106;
pub(crate) const KEY_END: u32 = 107;
pub(crate) const KEY_DOWN: u32 = 108;
pub(crate) const KEY_PAGEDOWN: u32 = 109;
#[cfg(not(target_os = "macos"))]
pub(crate) const KEY_INSERT: u32 = 110;
pub(crate) const KEY_DELETE: u32 = 111;
pub(crate) const KEY_LEFTMETA: u32 = 125;
#[cfg(not(target_os = "macos"))]
pub(crate) const KEY_COMPOSE: u32 = 127;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EvdevKey {
    pub(crate) code: u32,
    pub(crate) needs_shift: bool,
}

impl EvdevKey {
    const fn plain(code: u32) -> Self {
        Self { code, needs_shift: false }
    }

    const fn shifted(code: u32) -> Self {
        Self { code, needs_shift: true }
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn evdev_button_code(button: Button) -> Result<u32, PlatformError> {
    match button {
        Button::Left => Ok(BTN_LEFT),
        Button::Right => Ok(BTN_RIGHT),
        Button::Middle => Ok(BTN_MIDDLE),
        other => Err(PlatformError::Input(format!("unsupported mouse button: {other:?}"))),
    }
}

pub(crate) fn evdev_for_key(key: Key) -> Result<EvdevKey, PlatformError> {
    match key {
        Key::Return => Ok(EvdevKey::plain(KEY_ENTER)),
        Key::Tab => Ok(EvdevKey::plain(KEY_TAB)),
        Key::Space => Ok(EvdevKey::plain(KEY_SPACE)),
        Key::Backspace => Ok(EvdevKey::plain(KEY_BACKSPACE)),
        Key::Delete => Ok(EvdevKey::plain(KEY_DELETE)),
        Key::Escape => Ok(EvdevKey::plain(KEY_ESC)),
        Key::UpArrow => Ok(EvdevKey::plain(KEY_UP)),
        Key::DownArrow => Ok(EvdevKey::plain(KEY_DOWN)),
        Key::LeftArrow => Ok(EvdevKey::plain(KEY_LEFT)),
        Key::RightArrow => Ok(EvdevKey::plain(KEY_RIGHT)),
        Key::Home => Ok(EvdevKey::plain(KEY_HOME)),
        Key::End => Ok(EvdevKey::plain(KEY_END)),
        Key::PageUp => Ok(EvdevKey::plain(KEY_PAGEUP)),
        Key::PageDown => Ok(EvdevKey::plain(KEY_PAGEDOWN)),
        #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
        Key::Insert => Ok(EvdevKey::plain(KEY_INSERT)),
        Key::CapsLock => Ok(EvdevKey::plain(KEY_CAPSLOCK)),
        #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
        Key::PrintScr => Ok(EvdevKey::plain(KEY_SYSRQ)),
        #[cfg(all(unix, not(target_os = "macos")))]
        Key::LMenu => Ok(EvdevKey::plain(KEY_COMPOSE)),
        #[cfg(target_os = "windows")]
        Key::Apps => Ok(EvdevKey::plain(KEY_COMPOSE)),
        Key::Shift | Key::LShift | Key::RShift => Ok(EvdevKey::plain(KEY_LEFTSHIFT)),
        Key::Control | Key::LControl | Key::RControl => Ok(EvdevKey::plain(KEY_LEFTCTRL)),
        Key::Alt | Key::Option => Ok(EvdevKey::plain(KEY_LEFTALT)),
        Key::Meta => Ok(EvdevKey::plain(KEY_LEFTMETA)),
        Key::F1 => Ok(EvdevKey::plain(KEY_F1)),
        Key::F2 => Ok(EvdevKey::plain(KEY_F2)),
        Key::F3 => Ok(EvdevKey::plain(KEY_F3)),
        Key::F4 => Ok(EvdevKey::plain(KEY_F4)),
        Key::F5 => Ok(EvdevKey::plain(KEY_F5)),
        Key::F6 => Ok(EvdevKey::plain(KEY_F6)),
        Key::F7 => Ok(EvdevKey::plain(KEY_F7)),
        Key::F8 => Ok(EvdevKey::plain(KEY_F8)),
        Key::F9 => Ok(EvdevKey::plain(KEY_F9)),
        Key::F10 => Ok(EvdevKey::plain(KEY_F10)),
        Key::F11 => Ok(EvdevKey::plain(KEY_F11)),
        Key::F12 => Ok(EvdevKey::plain(KEY_F12)),
        Key::Unicode(ch) => evdev_for_char(ch)
            .ok_or_else(|| PlatformError::Input(format!("unsupported Linux evdev key character: {ch:?}"))),
        other => Err(PlatformError::Input(format!("unsupported Linux evdev key: {other:?}"))),
    }
}

/// Maps standard US-QWERTY ASCII characters to Linux evdev keycodes and shift state.
pub(crate) fn evdev_for_char(ch: char) -> Option<EvdevKey> {
    let key = match ch {
        '\n' | '\r' => EvdevKey::plain(KEY_ENTER),
        '\t' => EvdevKey::plain(KEY_TAB),
        ' ' => EvdevKey::plain(KEY_SPACE),
        'a' => EvdevKey::plain(KEY_A),
        'b' => EvdevKey::plain(KEY_B),
        'c' => EvdevKey::plain(KEY_C),
        'd' => EvdevKey::plain(KEY_D),
        'e' => EvdevKey::plain(KEY_E),
        'f' => EvdevKey::plain(KEY_F),
        'g' => EvdevKey::plain(KEY_G),
        'h' => EvdevKey::plain(KEY_H),
        'i' => EvdevKey::plain(KEY_I),
        'j' => EvdevKey::plain(KEY_J),
        'k' => EvdevKey::plain(KEY_K),
        'l' => EvdevKey::plain(KEY_L),
        'm' => EvdevKey::plain(KEY_M),
        'n' => EvdevKey::plain(KEY_N),
        'o' => EvdevKey::plain(KEY_O),
        'p' => EvdevKey::plain(KEY_P),
        'q' => EvdevKey::plain(KEY_Q),
        'r' => EvdevKey::plain(KEY_R),
        's' => EvdevKey::plain(KEY_S),
        't' => EvdevKey::plain(KEY_T),
        'u' => EvdevKey::plain(KEY_U),
        'v' => EvdevKey::plain(KEY_V),
        'w' => EvdevKey::plain(KEY_W),
        'x' => EvdevKey::plain(KEY_X),
        'y' => EvdevKey::plain(KEY_Y),
        'z' => EvdevKey::plain(KEY_Z),
        'A' => EvdevKey::shifted(KEY_A),
        'B' => EvdevKey::shifted(KEY_B),
        'C' => EvdevKey::shifted(KEY_C),
        'D' => EvdevKey::shifted(KEY_D),
        'E' => EvdevKey::shifted(KEY_E),
        'F' => EvdevKey::shifted(KEY_F),
        'G' => EvdevKey::shifted(KEY_G),
        'H' => EvdevKey::shifted(KEY_H),
        'I' => EvdevKey::shifted(KEY_I),
        'J' => EvdevKey::shifted(KEY_J),
        'K' => EvdevKey::shifted(KEY_K),
        'L' => EvdevKey::shifted(KEY_L),
        'M' => EvdevKey::shifted(KEY_M),
        'N' => EvdevKey::shifted(KEY_N),
        'O' => EvdevKey::shifted(KEY_O),
        'P' => EvdevKey::shifted(KEY_P),
        'Q' => EvdevKey::shifted(KEY_Q),
        'R' => EvdevKey::shifted(KEY_R),
        'S' => EvdevKey::shifted(KEY_S),
        'T' => EvdevKey::shifted(KEY_T),
        'U' => EvdevKey::shifted(KEY_U),
        'V' => EvdevKey::shifted(KEY_V),
        'W' => EvdevKey::shifted(KEY_W),
        'X' => EvdevKey::shifted(KEY_X),
        'Y' => EvdevKey::shifted(KEY_Y),
        'Z' => EvdevKey::shifted(KEY_Z),
        '1' => EvdevKey::plain(KEY_1),
        '2' => EvdevKey::plain(KEY_2),
        '3' => EvdevKey::plain(KEY_3),
        '4' => EvdevKey::plain(KEY_4),
        '5' => EvdevKey::plain(KEY_5),
        '6' => EvdevKey::plain(KEY_6),
        '7' => EvdevKey::plain(KEY_7),
        '8' => EvdevKey::plain(KEY_8),
        '9' => EvdevKey::plain(KEY_9),
        '0' => EvdevKey::plain(KEY_0),
        '!' => EvdevKey::shifted(KEY_1),
        '@' => EvdevKey::shifted(KEY_2),
        '#' => EvdevKey::shifted(KEY_3),
        '$' => EvdevKey::shifted(KEY_4),
        '%' => EvdevKey::shifted(KEY_5),
        '^' => EvdevKey::shifted(KEY_6),
        '&' => EvdevKey::shifted(KEY_7),
        '*' => EvdevKey::shifted(KEY_8),
        '(' => EvdevKey::shifted(KEY_9),
        ')' => EvdevKey::shifted(KEY_0),
        '-' => EvdevKey::plain(KEY_MINUS),
        '_' => EvdevKey::shifted(KEY_MINUS),
        '=' => EvdevKey::plain(KEY_EQUAL),
        '+' => EvdevKey::shifted(KEY_EQUAL),
        '[' => EvdevKey::plain(KEY_LEFTBRACE),
        '{' => EvdevKey::shifted(KEY_LEFTBRACE),
        ']' => EvdevKey::plain(KEY_RIGHTBRACE),
        '}' => EvdevKey::shifted(KEY_RIGHTBRACE),
        ';' => EvdevKey::plain(KEY_SEMICOLON),
        ':' => EvdevKey::shifted(KEY_SEMICOLON),
        '\'' => EvdevKey::plain(KEY_APOSTROPHE),
        '"' => EvdevKey::shifted(KEY_APOSTROPHE),
        '`' => EvdevKey::plain(KEY_GRAVE),
        '~' => EvdevKey::shifted(KEY_GRAVE),
        '\\' => EvdevKey::plain(KEY_BACKSLASH),
        '|' => EvdevKey::shifted(KEY_BACKSLASH),
        ',' => EvdevKey::plain(KEY_COMMA),
        '<' => EvdevKey::shifted(KEY_COMMA),
        '.' => EvdevKey::plain(KEY_DOT),
        '>' => EvdevKey::shifted(KEY_DOT),
        '/' => EvdevKey::plain(KEY_SLASH),
        '?' => EvdevKey::shifted(KEY_SLASH),
        _ => return None,
    };
    Some(key)
}
