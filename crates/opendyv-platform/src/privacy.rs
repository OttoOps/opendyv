use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Instant;

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};

use crate::lens::LensSource;
use crate::window_tracking::WindowId;

pub(crate) mod a11y;
mod guard;
mod health;
mod lock;
mod masker;
mod pending;
mod provider;
mod reveal;
mod secrets;
mod segment;
mod sources;

pub use a11y::{ProbeError, at_spi_available, is_focused_node_password};
pub use guard::{GUARD_LINGER, Outline, ScreenGuard, ScreenGuards};
pub use health::{EncodedMask, FrameMask, PrivacyHealth};
pub use lock::lock_monitor_available;
pub use masker::{
    CURTAIN_CAPTION, DesktopRect, ExclusionRect, LABEL_INK, MASK_FILL, MaskGeometry, MaskPlan, Masker, PixelRect,
};
pub use pending::PendingWindow;
pub(crate) use provider::{DesktopResume, FrameDecision, FramePlan, HandBack, LensFrame, MaskStage};
pub use provider::{MissingSource, PrivacyMaskProvider, WindowScope, paint_region_preview};
pub use reveal::{ActiveReveal, Reveal, RevealFor, RevealTarget};
pub use secrets::{SecretPattern, SecretPatterns};
pub(crate) use segment::Segment;
pub use sources::{MaskSource, SourceFault, Unavailable, staleness_limit};

const RECT_EDGE_TOLERANCE: f64 = 1e-9;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppPolicyMode {
    #[default]
    Denylist,
    Allowlist,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaskStyle {
    #[default]
    OpaqueLabeled,
    SolidBlack,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleMode {
    Deny,
    Allow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegionKind {
    Exclude,
    Spotlight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RuleScope {
    #[default]
    Persistent,
    Session,
    TemporaryUntil(Instant),
}

impl RuleScope {
    pub fn is_active(self, now: Instant) -> bool {
        match self {
            Self::TemporaryUntil(deadline) => now < deadline,
            Self::Persistent | Self::Session => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchField {
    AppId,
    WmClass,
    Executable,
    BundleId,
    TitleGlob,
}

impl MatchField {
    fn name(self) -> &'static str {
        match self {
            Self::AppId => "app_id",
            Self::WmClass => "wm_class",
            Self::Executable => "executable",
            Self::BundleId => "bundle_id",
            Self::TitleGlob => "title_glob",
        }
    }
}

/// What a window tracker knows about one window. A field the platform cannot report stays `None`,
/// and a matcher on a missing field never matches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowIdentity<'a> {
    pub app_id: Option<&'a str>,
    pub wm_class: Option<&'a str>,
    pub wm_instance: Option<&'a str>,
    pub executable: Option<&'a str>,
    pub bundle_id: Option<&'a str>,
    pub title: Option<&'a str>,
}

impl WindowIdentity<'_> {
    fn matches(&self, field: MatchField, expected: &str) -> bool {
        match field {
            MatchField::AppId => self.app_id.is_some_and(|actual| actual.eq_ignore_ascii_case(expected)),
            MatchField::WmClass => [self.wm_class, self.wm_instance]
                .into_iter()
                .flatten()
                .any(|actual| actual.eq_ignore_ascii_case(expected)),
            MatchField::Executable => self.executable.is_some_and(|actual| executable_matches(expected, actual)),
            MatchField::BundleId => self.bundle_id.is_some_and(|actual| actual.eq_ignore_ascii_case(expected)),
            MatchField::TitleGlob => self.title.is_some_and(|actual| glob_matches(expected, actual)),
        }
    }
}

fn executable_matches(expected: &str, actual: &str) -> bool {
    if expected.contains(['/', '\\']) {
        expected.eq_ignore_ascii_case(actual)
    } else {
        file_name(actual).eq_ignore_ascii_case(expected)
    }
}

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn glob_matches(pattern: &str, text: &str) -> bool {
    let pattern = fold_case(pattern);
    let text = fold_case(text);
    let (mut p, mut t) = (0, 0);
    let mut backtrack: Option<(usize, usize)> = None;
    while t < text.len() {
        match pattern.get(p) {
            Some('*') => {
                backtrack = Some((p, t));
                p += 1;
            }
            Some(&c) if c == '?' || c == text[t] => {
                p += 1;
                t += 1;
            }
            _ => match backtrack {
                Some((star, consumed)) => {
                    p = star + 1;
                    t = consumed + 1;
                    backtrack = Some((star, consumed + 1));
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

fn fold_case(text: &str) -> Vec<char> {
    text.chars().flat_map(char::to_lowercase).map(|c| if c == 'ς' { 'σ' } else { c }).collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppMatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wm_class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_glob: Option<String>,
}

impl AppMatch {
    fn fields(&self) -> impl Iterator<Item = (MatchField, &str)> {
        [
            (MatchField::AppId, &self.app_id),
            (MatchField::WmClass, &self.wm_class),
            (MatchField::Executable, &self.executable),
            (MatchField::BundleId, &self.bundle_id),
            (MatchField::TitleGlob, &self.title_glob),
        ]
        .into_iter()
        .filter_map(|(field, value)| value.as_deref().map(|value| (field, value)))
    }

    pub fn matches(&self, window: &WindowIdentity<'_>) -> bool {
        let mut fields = self.fields().peekable();
        fields.peek().is_some() && fields.all(|(field, expected)| window.matches(field, expected))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppRule {
    #[serde(default = "enabled_by_default", skip_serializing_if = "is_enabled")]
    pub enabled: bool,
    pub id: String,
    pub label: String,
    pub mode: RuleMode,
    #[serde(rename = "match")]
    pub matcher: AppMatch,
    #[serde(skip)]
    pub scope: RuleScope,
}

impl AppRule {
    pub fn is_active(&self, now: Instant) -> bool {
        self.enabled && self.scope.is_active(now)
    }

    pub fn validate(&self) -> Result<(), PolicyError> {
        validate_id(&self.id)?;
        let mut fields = self.matcher.fields().peekable();
        if fields.peek().is_none() {
            return Err(PolicyError::EmptyMatcher(self.id.clone()));
        }
        match fields.find(|(_, value)| value.trim().is_empty()) {
            Some((field, _)) => Err(PolicyError::EmptyMatcherField { id: self.id.clone(), field: field.name() }),
            None => Ok(()),
        }
    }
}

fn validate_id(id: &str) -> Result<(), PolicyError> {
    if id.trim().is_empty() { Err(PolicyError::EmptyId) } else { Ok(()) }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "[f64; 4]", into = "[f64; 4]")]
pub struct NormalizedRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl NormalizedRect {
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Result<Self, PolicyError> {
        let values = [x, y, width, height];
        let fits =
            |start: f64, extent: f64| start >= 0.0 && extent > 0.0 && start + extent <= 1.0 + RECT_EDGE_TOLERANCE;
        if !values.iter().all(|value| value.is_finite()) || !fits(x, width) || !fits(y, height) {
            return Err(PolicyError::InvalidRect(values));
        }
        let (width, height) = (width.min(1.0 - x), height.min(1.0 - y));
        if width > 0.0 && height > 0.0 {
            Ok(Self { x, y, width, height })
        } else {
            Err(PolicyError::InvalidRect(values))
        }
    }

    pub fn x(&self) -> f64 {
        self.x
    }

    pub fn y(&self) -> f64 {
        self.y
    }

    pub fn width(&self) -> f64 {
        self.width
    }

    pub fn height(&self) -> f64 {
        self.height
    }
}

impl TryFrom<[f64; 4]> for NormalizedRect {
    type Error = PolicyError;

    fn try_from([x, y, width, height]: [f64; 4]) -> Result<Self, Self::Error> {
        Self::new(x, y, width, height)
    }
}

impl From<NormalizedRect> for [f64; 4] {
    fn from(rect: NormalizedRect) -> Self {
        [rect.x, rect.y, rect.width, rect.height]
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegionMask {
    pub id: String,
    pub label: String,
    pub kind: RegionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    pub rect: NormalizedRect,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    #[serde(skip)]
    pub scope: RuleScope,
}

fn is_enabled(enabled: &bool) -> bool {
    *enabled
}

fn enabled_by_default() -> bool {
    true
}

impl RegionMask {
    pub fn validate(&self) -> Result<(), PolicyError> {
        validate_id(&self.id)?;
        match &self.display {
            Some(display) if display.trim().is_empty() => Err(PolicyError::EmptyDisplay(self.id.clone())),
            _ => Ok(()),
        }
    }

    fn is_enabled_spotlight(&self) -> bool {
        self.enabled && self.kind == RegionKind::Spotlight
    }
}

fn displays_overlap(a: &Option<String>, b: &Option<String>) -> bool {
    a.is_none() || b.is_none() || a == b
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shield {
    MaskSelf,
    MaskNotifications,
    MaskPasswordFields,
    RedactSecretPatterns,
    MaskUnknownWindows,
    BlankOnScreenLock,
    MuteMicOnCurtain,
}

impl Shield {
    pub const ALL: [Shield; 7] = [
        Self::MaskSelf,
        Self::MaskNotifications,
        Self::MaskPasswordFields,
        Self::RedactSecretPatterns,
        Self::MaskUnknownWindows,
        Self::BlankOnScreenLock,
        Self::MuteMicOnCurtain,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::MaskSelf => "mask_self",
            Self::MaskNotifications => "mask_notifications",
            Self::MaskPasswordFields => "mask_password_fields",
            Self::RedactSecretPatterns => "redact_secret_patterns",
            Self::MaskUnknownWindows => "mask_unknown_windows",
            Self::BlankOnScreenLock => "blank_on_screen_lock",
            Self::MuteMicOnCurtain => "mute_mic_on_curtain",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AutoShieldConfig {
    pub mask_self: bool,
    pub mask_notifications: bool,
    pub mask_password_fields: bool,
    pub redact_secret_patterns: bool,
    pub mask_unknown_windows: bool,
    pub blank_on_screen_lock: bool,
    pub mute_mic_on_curtain: bool,
}

impl AutoShieldConfig {
    pub fn get(&self, shield: Shield) -> bool {
        match shield {
            Shield::MaskSelf => self.mask_self,
            Shield::MaskNotifications => self.mask_notifications,
            Shield::MaskPasswordFields => self.mask_password_fields,
            Shield::RedactSecretPatterns => self.redact_secret_patterns,
            Shield::MaskUnknownWindows => self.mask_unknown_windows,
            Shield::BlankOnScreenLock => self.blank_on_screen_lock,
            Shield::MuteMicOnCurtain => self.mute_mic_on_curtain,
        }
    }

    pub fn set(&mut self, shield: Shield, on: bool) {
        *self.slot(shield) = on;
    }

    fn slot(&mut self, shield: Shield) -> &mut bool {
        match shield {
            Shield::MaskSelf => &mut self.mask_self,
            Shield::MaskNotifications => &mut self.mask_notifications,
            Shield::MaskPasswordFields => &mut self.mask_password_fields,
            Shield::RedactSecretPatterns => &mut self.redact_secret_patterns,
            Shield::MaskUnknownWindows => &mut self.mask_unknown_windows,
            Shield::BlankOnScreenLock => &mut self.blank_on_screen_lock,
            Shield::MuteMicOnCurtain => &mut self.mute_mic_on_curtain,
        }
    }

    fn all() -> Self {
        let mut config = Self::default();
        for shield in Shield::ALL {
            config.set(shield, true);
        }
        config
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputGate {
    ConfirmOnAppSwitch,
    ConfirmOnPasswordField,
    ConfirmOnTerminalType,
}

impl InputGate {
    pub const ALL: [InputGate; 3] =
        [Self::ConfirmOnAppSwitch, Self::ConfirmOnPasswordField, Self::ConfirmOnTerminalType];

    pub fn name(self) -> &'static str {
        match self {
            Self::ConfirmOnAppSwitch => "confirm_on_app_switch",
            Self::ConfirmOnPasswordField => "confirm_on_password_field",
            Self::ConfirmOnTerminalType => "confirm_on_terminal_type",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InputGateConfig {
    pub confirm_on_app_switch: bool,
    pub confirm_on_password_field: bool,
    pub confirm_on_terminal_type: bool,
    pub denied_hotkeys: BTreeSet<Hotkey>,
}

impl InputGateConfig {
    pub fn get(&self, gate: InputGate) -> bool {
        match gate {
            InputGate::ConfirmOnAppSwitch => self.confirm_on_app_switch,
            InputGate::ConfirmOnPasswordField => self.confirm_on_password_field,
            InputGate::ConfirmOnTerminalType => self.confirm_on_terminal_type,
        }
    }

    pub fn set(&mut self, gate: InputGate, on: bool) {
        match gate {
            InputGate::ConfirmOnAppSwitch => self.confirm_on_app_switch = on,
            InputGate::ConfirmOnPasswordField => self.confirm_on_password_field = on,
            InputGate::ConfirmOnTerminalType => self.confirm_on_terminal_type = on,
        }
    }

    /// Whether a confirmation gate has to know which window input reaches.
    pub(crate) fn needs_windows(&self) -> bool {
        self.confirm_on_app_switch || self.confirm_on_terminal_type
    }

    pub fn denies(&self, pressed: &Hotkey) -> bool {
        self.denies_chord(&pressed.chord())
    }

    pub(crate) fn denies_chord(&self, pressed: &Chord) -> bool {
        self.denied_hotkeys.iter().any(|denied| denied.chord() == *pressed)
    }
}

/// A chord as the input driver sends it: its modifiers and the key it presses, with a character
/// that needs Shift folded into Shift and the unshifted key, as the evdev keymap types it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Chord {
    modifiers: u8,
    key: Option<ChordKey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ChordKey {
    Evdev(u32),
    Other(String),
}

impl Chord {
    /// The chord pressing `key` makes while `held` are down. Held keys that are no modifier do
    /// not change which shortcut fires.
    pub(crate) fn new(held: impl IntoIterator<Item = enigo::Key>, key: enigo::Key) -> Self {
        let modifiers = held.into_iter().filter_map(modifier_of).fold(0, |bits, bit| bits | bit);
        match modifier_of(key) {
            Some(bit) => Self { modifiers: modifiers | bit, key: None },
            None => {
                let (shift, key) = chord_key(key);
                Self { modifiers: modifiers | shift, key: Some(key) }
            }
        }
    }

    /// Whether the chord presses Enter, with any modifiers.
    pub(crate) fn enters(&self) -> bool {
        self.key == Some(ChordKey::Evdev(crate::linux_evdev::KEY_ENTER))
    }

    /// Whether the chord is a paste shortcut in a terminal or another app: Ctrl or Super with V,
    /// with or without Shift, or Shift+Insert.
    pub(crate) fn pastes(&self) -> bool {
        use crate::linux_evdev::{KEY_INSERT, KEY_V};
        match self.key {
            Some(ChordKey::Evdev(KEY_V)) => self.modifiers & (CTRL | SUPER) != 0,
            Some(ChordKey::Evdev(KEY_INSERT)) => self.modifiers & SHIFT != 0,
            _ => false,
        }
    }
}

fn modifier_of(key: enigo::Key) -> Option<u8> {
    use enigo::Key;
    match key {
        Key::Shift | Key::LShift | Key::RShift => Some(SHIFT),
        Key::Control | Key::LControl | Key::RControl => Some(CTRL),
        Key::Alt | Key::Option => Some(ALT),
        Key::Meta => Some(SUPER),
        _ => None,
    }
}

fn chord_key(key: enigo::Key) -> (u8, ChordKey) {
    match crate::linux_evdev::evdev_for_key(key) {
        Ok(evdev) => (if evdev.needs_shift { SHIFT } else { 0 }, ChordKey::Evdev(evdev.code)),
        Err(_) => (0, ChordKey::Other(format!("{key:?}"))),
    }
}

const CTRL: u8 = 1;
const ALT: u8 = 1 << 1;
const SHIFT: u8 = 1 << 2;
const SUPER: u8 = 1 << 3;
const CMD: u8 = 1 << 4;
const MODIFIER_NAMES: [(u8, &str); 5] =
    [(CTRL, "ctrl"), (ALT, "alt"), (SHIFT, "shift"), (SUPER, "super"), (CMD, "cmd")];

/// A key chord normalized across modifier and key aliases. `cmd` stays symbolic until
/// [`Hotkey::resolved`], which maps it the way the input driver does: Super on macOS, Ctrl elsewhere.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Hotkey {
    modifiers: u8,
    key: Option<String>,
}

impl Hotkey {
    pub fn parse(text: &str) -> Result<Self, PolicyError> {
        Self::from_keys(text.split('+'))
    }

    pub fn from_keys<'a>(keys: impl IntoIterator<Item = &'a str>) -> Result<Self, PolicyError> {
        let parts: Vec<&str> = keys.into_iter().collect();
        let invalid = |reason| PolicyError::InvalidHotkey { hotkey: parts.join("+"), reason };
        if parts.is_empty() {
            return Err(invalid("no keys"));
        }
        let mut modifiers = 0;
        let mut key = None;
        for part in &parts {
            if let Some(bit) = modifier_bit(part) {
                modifiers |= bit;
                continue;
            }
            let normalized = normalize_key(part).ok_or_else(|| invalid("unknown key name"))?;
            if key.replace(normalized).is_some() {
                return Err(invalid("more than one non-modifier key"));
            }
        }
        Ok(Self { modifiers, key })
    }

    pub fn resolved(&self) -> Self {
        self.resolve_cmd(cfg!(target_os = "macos"))
    }

    fn resolve_cmd(&self, cmd_is_super: bool) -> Self {
        let mut modifiers = self.modifiers & !CMD;
        if self.modifiers & CMD != 0 {
            modifiers |= if cmd_is_super { SUPER } else { CTRL };
        }
        Self { modifiers, key: self.key.clone() }
    }

    pub(crate) fn chord(&self) -> Chord {
        let resolved = self.resolved();
        let Some(name) = resolved.key else {
            return Chord { modifiers: resolved.modifiers, key: None };
        };
        let (shift, key) = match crate::input::parse_key(&name) {
            Ok(key) => chord_key(key),
            Err(_) => (0, ChordKey::Other(name)),
        };
        Chord { modifiers: resolved.modifiers | shift, key: Some(key) }
    }
}

fn modifier_bit(name: &str) -> Option<u8> {
    match name.trim().to_lowercase().as_str() {
        "ctrl" | "control" => Some(CTRL),
        "alt" | "option" => Some(ALT),
        "shift" => Some(SHIFT),
        "super" | "meta" | "win" => Some(SUPER),
        "cmd" | "command" => Some(CMD),
        _ => None,
    }
}

fn normalize_key(name: &str) -> Option<String> {
    if name == " " {
        return Some("space".into());
    }
    let lower = name.trim().to_lowercase();
    let canonical = match lower.as_str() {
        "return" | "enter" => "enter",
        "delete" | "del" => "delete",
        "escape" | "esc" => "escape",
        "up" | "arrowup" => "up",
        "down" | "arrowdown" => "down",
        "left" | "arrowleft" => "left",
        "right" | "arrowright" => "right",
        "pageup" | "page_up" => "pageup",
        "pagedown" | "page_down" => "pagedown",
        "insert" | "ins" => "insert",
        "caps_lock" | "capslock" => "capslock",
        "print_screen" | "printscreen" | "prtsc" | "print" => "printscreen",
        "menu" | "context_menu" | "contextmenu" | "apps" => "menu",
        "plus" | "+" => "plus",
        "tab" | "space" | "backspace" | "home" | "end" | "f1" | "f2" | "f3" | "f4" | "f5" | "f6" | "f7" | "f8"
        | "f9" | "f10" | "f11" | "f12" => lower.as_str(),
        single if single.chars().count() == 1 => single,
        _ => return None,
    };
    Some(canonical.to_owned())
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names = MODIFIER_NAMES.iter().filter(|(bit, _)| self.modifiers & bit != 0).map(|(_, name)| *name);
        let parts: Vec<&str> = names.chain(self.key.as_deref()).collect();
        f.write_str(&parts.join("+"))
    }
}

impl TryFrom<String> for Hotkey {
    type Error = PolicyError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::parse(&text)
    }
}

impl From<Hotkey> for String {
    fn from(hotkey: Hotkey) -> Self {
        hotkey.to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensitiveAppPreset {
    PasswordManagers,
    Authenticators,
    AuthPrompts,
    PrivateBrowsing,
    ChatMail,
    Terminals,
}

impl SensitiveAppPreset {
    pub const ALL: [SensitiveAppPreset; 6] = [
        Self::PasswordManagers,
        Self::Authenticators,
        Self::AuthPrompts,
        Self::PrivateBrowsing,
        Self::ChatMail,
        Self::Terminals,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::PasswordManagers => "password_managers",
            Self::Authenticators => "authenticators",
            Self::AuthPrompts => "auth_prompts",
            Self::PrivateBrowsing => "private_browsing",
            Self::ChatMail => "chat_mail",
            Self::Terminals => "terminals",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::PasswordManagers => "Password manager",
            Self::Authenticators => "Authenticator",
            Self::AuthPrompts => "Authentication prompt",
            Self::PrivateBrowsing => "Private window",
            Self::ChatMail => "Chat or mail",
            Self::Terminals => "Terminal",
        }
    }

    pub fn matches(self, window: &WindowIdentity<'_>) -> bool {
        self.entries().iter().any(|&(field, expected)| window.matches(field, expected))
    }

    pub fn match_list(self) -> impl Iterator<Item = (&'static str, &'static str)> {
        self.entries().iter().map(|&(field, value)| (field.name(), value))
    }

    fn entries(self) -> &'static [(MatchField, &'static str)] {
        match self {
            Self::PasswordManagers => PASSWORD_MANAGERS,
            Self::Authenticators => AUTHENTICATORS,
            Self::AuthPrompts => AUTH_PROMPTS,
            Self::PrivateBrowsing => PRIVATE_BROWSING,
            Self::ChatMail => CHAT_MAIL,
            Self::Terminals => TERMINALS,
        }
    }
}

use MatchField::{AppId, BundleId, Executable, TitleGlob, WmClass};

const PASSWORD_MANAGERS: &[(MatchField, &str)] = &[
    (AppId, "org.keepassxc.KeePassXC"),
    (WmClass, "keepassxc"),
    (Executable, "keepassxc"),
    (Executable, "KeePassXC.exe"),
    (BundleId, "org.keepassxc.keepassxc"),
    (Executable, "KeePass.exe"),
    (AppId, "com.bitwarden.desktop"),
    (WmClass, "Bitwarden"),
    (Executable, "bitwarden"),
    (Executable, "Bitwarden.exe"),
    (BundleId, "com.bitwarden.desktop"),
    (WmClass, "1Password"),
    (Executable, "1password"),
    (Executable, "1Password.exe"),
    (BundleId, "com.1password.1password"),
    (AppId, "org.gnome.World.Secrets"),
    (AppId, "org.gnome.seahorse.Application"),
    (AppId, "org.kde.kwalletmanager5"),
    (BundleId, "com.apple.keychainaccess"),
    (BundleId, "com.apple.Passwords"),
];

const AUTHENTICATORS: &[(MatchField, &str)] = &[
    (AppId, "com.belmoussaoui.Authenticator"),
    (AppId, "com.yubico.yubioath"),
    (AppId, "io.ente.auth"),
    (AppId, "com.github.paolostivanin.OTPClient"),
];

const AUTH_PROMPTS: &[(MatchField, &str)] = &[
    (Executable, "pinentry"),
    (Executable, "pinentry-gtk-2"),
    (Executable, "pinentry-gnome3"),
    (Executable, "pinentry-qt"),
    (Executable, "pinentry-qt5"),
    (Executable, "pinentry-fltk"),
    (AppId, "gcr-prompter"),
    (Executable, "gcr-prompter"),
    (Executable, "polkit-gnome-authentication-agent-1"),
    (AppId, "org.kde.polkit-kde-authentication-agent-1"),
    (Executable, "polkit-kde-authentication-agent-1"),
    (Executable, "polkit-mate-authentication-agent-1"),
    (Executable, "lxpolkit"),
    (Executable, "lxqt-policykit-agent"),
    (Executable, "xfce-polkit"),
    (Executable, "hyprpolkitagent"),
    (Executable, "ssh-askpass"),
    (AppId, "org.kde.ksshaskpass"),
    (Executable, "ksshaskpass"),
    (Executable, "CredentialUIBroker.exe"),
    (Executable, "consent.exe"),
    (BundleId, "com.apple.SecurityAgent"),
    (BundleId, "org.gpgtools.pinentry-mac"),
];

const PRIVATE_BROWSING: &[(MatchField, &str)] = &[
    (TitleGlob, "*Private Browsing*"),
    (TitleGlob, "*Incognito*"),
    (TitleGlob, "*InPrivate*"),
    (WmClass, "Tor Browser"),
];

const CHAT_MAIL: &[(MatchField, &str)] = &[
    (AppId, "org.signal.Signal"),
    (WmClass, "Signal"),
    (Executable, "signal-desktop"),
    (Executable, "Signal.exe"),
    (BundleId, "org.whispersystems.signal-desktop"),
    (AppId, "org.telegram.desktop"),
    (Executable, "telegram-desktop"),
    (Executable, "Telegram.exe"),
    (BundleId, "ru.keepcoder.Telegram"),
    (AppId, "com.slack.Slack"),
    (WmClass, "Slack"),
    (Executable, "slack"),
    (Executable, "slack.exe"),
    (BundleId, "com.tinyspeck.slackmacgap"),
    (AppId, "com.discordapp.Discord"),
    (WmClass, "discord"),
    (Executable, "Discord.exe"),
    (BundleId, "com.hnc.Discord"),
    (AppId, "im.riot.Riot"),
    (WmClass, "Element"),
    (Executable, "element-desktop"),
    (BundleId, "im.riot.app"),
    (Executable, "ms-teams.exe"),
    (BundleId, "com.microsoft.teams2"),
    (Executable, "WhatsApp.exe"),
    (BundleId, "net.whatsapp.WhatsApp"),
    (AppId, "org.mozilla.Thunderbird"),
    (WmClass, "thunderbird"),
    (Executable, "thunderbird"),
    (Executable, "thunderbird.exe"),
    (BundleId, "org.mozilla.thunderbird"),
    (AppId, "org.gnome.Evolution"),
    (AppId, "org.gnome.Geary"),
    (AppId, "org.gnome.Fractal"),
    (AppId, "org.kde.kmail2"),
    (Executable, "olk.exe"),
    (Executable, "OUTLOOK.EXE"),
    (BundleId, "com.microsoft.Outlook"),
    (BundleId, "com.apple.mail"),
    (BundleId, "com.apple.MobileSMS"),
];

const TERMINALS: &[(MatchField, &str)] = &[
    (AppId, "org.gnome.Terminal"),
    (WmClass, "gnome-terminal-server"),
    (AppId, "org.gnome.Console"),
    (AppId, "org.gnome.Ptyxis"),
    (AppId, "org.kde.konsole"),
    (WmClass, "konsole"),
    (AppId, "Alacritty"),
    (WmClass, "Alacritty"),
    (AppId, "kitty"),
    (WmClass, "kitty"),
    (AppId, "foot"),
    (AppId, "footclient"),
    (AppId, "org.wezfurlong.wezterm"),
    (WmClass, "org.wezfurlong.wezterm"),
    (AppId, "com.mitchellh.ghostty"),
    (AppId, "com.gexperts.Tilix"),
    (WmClass, "Xfce4-terminal"),
    (WmClass, "XTerm"),
    (WmClass, "URxvt"),
    (Executable, "WindowsTerminal.exe"),
    (Executable, "OpenConsole.exe"),
    (Executable, "conhost.exe"),
    (BundleId, "com.apple.Terminal"),
    (BundleId, "com.googlecode.iterm2"),
    (BundleId, "com.mitchellh.ghostty"),
    (BundleId, "net.kovidgoyal.kitty"),
    (BundleId, "org.alacritty"),
    (BundleId, "com.github.wez.wezterm"),
];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum PrivacyProfile {
    #[default]
    Default,
    Strict,
    Coding,
    SingleApp,
    Named(ProfileName),
}

#[derive(Debug, Clone, Eq)]
pub struct ProfileName(String);

impl PartialEq for ProfileName {
    fn eq(&self, other: &Self) -> bool {
        self.0.eq_ignore_ascii_case(&other.0)
    }
}

impl Ord for ProfileName {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let folded = |b: u8| b.to_ascii_lowercase();
        self.0.bytes().map(folded).cmp(other.0.bytes().map(folded))
    }
}

impl PartialOrd for ProfileName {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl std::hash::Hash for ProfileName {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.to_ascii_lowercase().hash(state);
    }
}

impl<'de> Deserialize<'de> for PrivacyProfile {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        let profile = Self::try_from(name.clone()).map_err(serde::de::Error::custom)?;
        if profile.name() != name {
            return Err(serde::de::Error::custom(format_args!("use `{profile}` for this built-in profile")));
        }
        Ok(profile)
    }
}

impl Serialize for PrivacyProfile {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

impl TryFrom<String> for PrivacyProfile {
    type Error = &'static str;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        if let Some(profile) = Self::BUILT_INS.into_iter().find(|p| p.name().eq_ignore_ascii_case(&name)) {
            return Ok(profile);
        }
        if !(1..=64).contains(&name.len())
            || !name.as_bytes()[0].is_ascii_alphanumeric()
            || name.ends_with(' ')
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_'))
        {
            return Err(
                "use 1 to 64 ASCII letters, digits, spaces, hyphens or underscores, starting with a letter or digit and without trailing spaces",
            );
        }
        Ok(Self::Named(ProfileName(name)))
    }
}

impl PrivacyProfile {
    pub const BUILT_INS: [PrivacyProfile; 4] = [Self::Default, Self::Strict, Self::Coding, Self::SingleApp];

    pub fn name(&self) -> &str {
        match self {
            Self::Default => "Default",
            Self::Strict => "Strict",
            Self::Coding => "Coding",
            Self::SingleApp => "Single-App",
            Self::Named(name) => &name.0,
        }
    }

    pub fn is_builtin(&self) -> bool {
        !matches!(self, Self::Named(_))
    }

    /// `Default` restricts nothing, so a user who never opts in keeps today's behaviour.
    pub fn template(&self) -> Option<PrivacyPolicy> {
        use SensitiveAppPreset::{AuthPrompts, Authenticators, ChatMail, PasswordManagers, PrivateBrowsing};
        let denied_hotkeys = ["ctrl+alt+delete", "super+l"].into_iter().filter_map(|h| Hotkey::parse(h).ok()).collect();
        let secrets = BTreeSet::from([PasswordManagers, Authenticators, AuthPrompts]);
        let shields = AutoShieldConfig {
            mask_self: true,
            blank_on_screen_lock: true,
            mute_mic_on_curtain: true,
            ..Default::default()
        };
        Some(match self {
            Self::Named(_) => return None,
            Self::Default => PrivacyPolicy::default(),
            Self::Strict => PrivacyPolicy {
                presets: BTreeSet::from([PasswordManagers, Authenticators, AuthPrompts, PrivateBrowsing, ChatMail]),
                mask_style: MaskStyle::SolidBlack,
                shields: AutoShieldConfig::all(),
                input_gates: InputGateConfig {
                    confirm_on_app_switch: true,
                    confirm_on_password_field: true,
                    confirm_on_terminal_type: true,
                    denied_hotkeys,
                },
                ..PrivacyPolicy::default()
            },
            Self::Coding => PrivacyPolicy {
                presets: BTreeSet::from([PasswordManagers, Authenticators, AuthPrompts, PrivateBrowsing, ChatMail]),
                app_rules: vec![AppRule {
                    enabled: true,
                    id: "coding-env-files".into(),
                    label: "Environment file".into(),
                    mode: RuleMode::Deny,
                    matcher: AppMatch { title_glob: Some("*.env*".into()), ..AppMatch::default() },
                    scope: RuleScope::Persistent,
                }],
                shields: AutoShieldConfig { mask_password_fields: true, redact_secret_patterns: true, ..shields },
                input_gates: InputGateConfig { confirm_on_password_field: true, denied_hotkeys, ..Default::default() },
                ..PrivacyPolicy::default()
            },
            Self::SingleApp => PrivacyPolicy {
                app_policy_mode: AppPolicyMode::Allowlist,
                presets: secrets,
                shields: AutoShieldConfig { mask_notifications: true, mask_unknown_windows: true, ..shields },
                input_gates: InputGateConfig { confirm_on_app_switch: true, denied_hotkeys, ..Default::default() },
                ..PrivacyPolicy::default()
            },
        })
    }
}

impl fmt::Display for PrivacyProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LensAppField {
    AppId,
    WmClass,
    Executable,
    BundleId,
}

impl LensAppField {
    pub const ALL: [Self; 4] = [Self::AppId, Self::WmClass, Self::Executable, Self::BundleId];

    pub fn name(self) -> &'static str {
        match self {
            Self::AppId => "app_id",
            Self::WmClass => "wm_class",
            Self::Executable => "executable",
            Self::BundleId => "bundle_id",
        }
    }

    pub fn matcher(self, value: &str) -> AppMatch {
        let value = Some(value.to_owned());
        match self {
            Self::AppId => AppMatch { app_id: value, ..AppMatch::default() },
            Self::WmClass => AppMatch { wm_class: value, ..AppMatch::default() },
            Self::Executable => AppMatch { executable: value, ..AppMatch::default() },
            Self::BundleId => AppMatch { bundle_id: value, ..AppMatch::default() },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileLensKind {
    App,
    Window,
    Workspace,
    Portal,
}

impl ProfileLensKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Window => "window",
            Self::Workspace => "workspace",
            Self::Portal => "portal",
        }
    }
}

/// An App Lens saved in a privacy profile. `Portal` carries no `children` flag because the desktop
/// portal streams only the single window the user picks.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", try_from = "RawProfileLens")]
pub enum ProfileLens {
    App {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        field: Option<LensAppField>,
        value: String,
        #[serde(default, skip_serializing_if = "is_false")]
        children: bool,
    },
    Window {
        id: WindowId,
        #[serde(default, skip_serializing_if = "is_false")]
        children: bool,
    },
    Workspace {
        name: String,
        #[serde(default, skip_serializing_if = "is_false")]
        children: bool,
    },
    Portal,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum RawProfileLens {
    App {
        #[serde(default)]
        field: Option<LensAppField>,
        value: String,
        #[serde(default)]
        children: bool,
    },
    Window {
        id: WindowId,
        #[serde(default)]
        children: bool,
    },
    Workspace {
        name: String,
        #[serde(default)]
        children: bool,
    },
    Portal {},
}

impl TryFrom<RawProfileLens> for ProfileLens {
    type Error = PolicyError;

    fn try_from(raw: RawProfileLens) -> Result<Self, Self::Error> {
        let lens = match raw {
            RawProfileLens::App { field, value, children } => Self::App { field, value, children },
            RawProfileLens::Window { id, children } => Self::Window { id, children },
            RawProfileLens::Workspace { name, children } => Self::Workspace { name, children },
            RawProfileLens::Portal {} => Self::Portal,
        };
        lens.validate()?;
        Ok(lens)
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl ProfileLens {
    pub fn kind(&self) -> ProfileLensKind {
        match self {
            Self::App { .. } => ProfileLensKind::App,
            Self::Window { .. } => ProfileLensKind::Window,
            Self::Workspace { .. } => ProfileLensKind::Workspace,
            Self::Portal => ProfileLensKind::Portal,
        }
    }

    pub fn children(&self) -> bool {
        match self {
            Self::App { children, .. } | Self::Window { children, .. } | Self::Workspace { children, .. } => *children,
            Self::Portal => false,
        }
    }

    pub fn is_portal(&self) -> bool {
        matches!(self, Self::Portal)
    }

    pub fn validate(&self) -> Result<(), PolicyError> {
        match self {
            Self::App { value, .. } => {
                if value.trim().is_empty() || value.contains(['\n', '\r', '\0']) {
                    return Err(PolicyError::InvalidLens(
                        "app lens target must be a non-empty single-line app identity",
                    ));
                }
            }
            Self::Workspace { name, .. } => {
                if name.trim().is_empty() || name.contains(['\n', '\r', '\0']) {
                    return Err(PolicyError::InvalidLens(
                        "workspace lens target must be a non-empty single-line workspace name or index",
                    ));
                }
            }
            Self::Window { .. } | Self::Portal => {}
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(try_from = "RawPrivacyPolicy")]
pub struct PrivacyPolicy {
    pub app_policy_mode: AppPolicyMode,
    pub presets: BTreeSet<SensitiveAppPreset>,
    pub app_rules: Vec<AppRule>,
    pub regions: Vec<RegionMask>,
    pub mask_style: MaskStyle,
    #[serde(skip_serializing_if = "SecretPatterns::is_empty")]
    pub secret_patterns: SecretPatterns,
    pub shields: AutoShieldConfig,
    pub input_gates: InputGateConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lens: Option<ProfileLens>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawPrivacyPolicy {
    app_policy_mode: AppPolicyMode,
    presets: BTreeSet<SensitiveAppPreset>,
    app_rules: Vec<AppRule>,
    regions: Vec<RegionMask>,
    mask_style: MaskStyle,
    secret_patterns: SecretPatterns,
    shields: AutoShieldConfig,
    input_gates: InputGateConfig,
    lens: Option<ProfileLens>,
}

impl TryFrom<RawPrivacyPolicy> for PrivacyPolicy {
    type Error = PolicyError;

    fn try_from(raw: RawPrivacyPolicy) -> Result<Self, Self::Error> {
        let policy = Self {
            app_policy_mode: raw.app_policy_mode,
            presets: raw.presets,
            app_rules: raw.app_rules,
            regions: raw.regions,
            mask_style: raw.mask_style,
            secret_patterns: raw.secret_patterns,
            shields: raw.shields,
            input_gates: raw.input_gates,
            lens: raw.lens,
        };
        policy.validate()?;
        Ok(policy)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AppDecision<'a> {
    Allowed,
    Denied(DenyMatch<'a>),
    NotAllowlisted,
}

impl AppDecision<'_> {
    pub fn is_protected(&self) -> bool {
        !matches!(self, Self::Allowed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DenyMatch<'a> {
    Rule(&'a AppRule),
    Preset(SensitiveAppPreset),
}

impl DenyMatch<'_> {
    pub fn label(&self) -> &str {
        match self {
            Self::Rule(rule) => &rule.label,
            Self::Preset(preset) => preset.label(),
        }
    }
}

impl PrivacyPolicy {
    pub fn validate(&self) -> Result<(), PolicyError> {
        self.secret_patterns.validate()?;
        if let Some(lens) = &self.lens {
            lens.validate()?;
        }
        let mut rule_ids = BTreeSet::new();
        for rule in &self.app_rules {
            rule.validate()?;
            if !rule_ids.insert(rule.id.as_str()) {
                return Err(PolicyError::DuplicateAppRule(rule.id.clone()));
            }
        }
        let mut region_ids = BTreeSet::new();
        for region in &self.regions {
            region.validate()?;
            if !region_ids.insert(region.id.as_str()) {
                return Err(PolicyError::DuplicateRegion(region.id.clone()));
            }
        }
        Ok(())
    }

    pub fn app_decision(&self, window: &WindowIdentity<'_>, now: Instant) -> AppDecision<'_> {
        let active =
            |mode: RuleMode| self.app_rules.iter().filter(move |rule| rule.mode == mode && rule.is_active(now));
        if let Some(rule) = active(RuleMode::Deny).find(|rule| rule.matcher.matches(window)) {
            return AppDecision::Denied(DenyMatch::Rule(rule));
        }
        if let Some(preset) = self.presets.iter().copied().find(|preset| preset.matches(window)) {
            return AppDecision::Denied(DenyMatch::Preset(preset));
        }
        match self.app_policy_mode {
            AppPolicyMode::Denylist => AppDecision::Allowed,
            AppPolicyMode::Allowlist if active(RuleMode::Allow).any(|rule| rule.matcher.matches(window)) => {
                AppDecision::Allowed
            }
            AppPolicyMode::Allowlist => AppDecision::NotAllowlisted,
        }
    }

    fn has_app_rule(&self, id: &str) -> bool {
        self.app_rules.iter().any(|rule| rule.id == id)
    }

    fn has_region(&self, id: &str) -> bool {
        self.regions.iter().any(|region| region.id == id)
    }

    fn validate_profile_layer(&self) -> Result<(), PolicyError> {
        self.validate()?;
        let mut scopes =
            self.app_rules.iter().map(|rule| rule.scope).chain(self.regions.iter().map(|region| region.scope));
        if scopes.all(|scope| scope == RuleScope::Persistent) {
            Ok(())
        } else {
            Err(PolicyError::ScopeMismatch { origin: PolicyOrigin::Profile })
        }
    }
}

/// Who asked for an edit, which decides the layer it lands in. `Profile` edits change the saved
/// profile; `Session` edits are the user's overrides for this session; `Mcp` and `Cli` may only add
/// session-scoped restrictions, and what `Cli` sets is locked for the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PolicyOrigin {
    Profile,
    Session,
    Mcp,
    Cli,
}

impl PolicyOrigin {
    fn restrict_only(self) -> bool {
        matches!(self, Self::Mcp | Self::Cli)
    }
}

impl fmt::Display for PolicyOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Profile => "profile",
            Self::Session => "session",
            Self::Mcp => "MCP",
            Self::Cli => "command-line",
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PolicyEdit {
    AddAppRule(AppRule),
    UpdateAppRule(AppRule),
    RemoveAppRule(String),
    AddRegion(RegionMask),
    UpdateRegion(RegionMask),
    PromoteRegion(String),
    RemoveRegion(String),
    AddSecretPatterns(SecretPatterns),
    SetSecretPatterns(SecretPatterns),
    SetShield(Shield, bool),
    SetInputGate(InputGate, bool),
    AddPreset(SensitiveAppPreset),
    RemovePreset(SensitiveAppPreset),
    AddDeniedHotkey(Hotkey),
    RemoveDeniedHotkey(Hotkey),
    SetAppPolicyMode(AppPolicyMode),
    SetMaskStyle(MaskStyle),
    SetLens(Option<ProfileLens>),
    SetCurtain(bool),
    SwitchProfile(PrivacyProfile, Box<PrivacyPolicy>),
    RenameProfile(PrivacyProfile),
    ExpireTemporary(Instant),
    Reveal(Reveal),
    EndReveal(RevealTarget),
}

impl PolicyEdit {
    fn validate(&self) -> Result<(), PolicyError> {
        match self {
            Self::AddAppRule(rule) | Self::UpdateAppRule(rule) => rule.validate(),
            Self::AddRegion(region) | Self::UpdateRegion(region) => region.validate(),
            Self::SetLens(Some(lens)) => lens.validate(),
            Self::SwitchProfile(_, policy) => policy.validate_profile_layer(),
            _ => Ok(()),
        }
    }

    fn added_scope(&self) -> Option<RuleScope> {
        match self {
            Self::AddAppRule(rule) | Self::UpdateAppRule(rule) => Some(rule.scope),
            Self::PromoteRegion(_) => Some(RuleScope::Persistent),
            Self::AddRegion(region) | Self::UpdateRegion(region) => Some(region.scope),
            _ => None,
        }
    }

    fn only_restricts(&self, origin: PolicyOrigin, effective: &PrivacyPolicy) -> bool {
        match self {
            Self::AddAppRule(rule) => {
                rule.enabled
                    && match rule.mode {
                        RuleMode::Deny => true,
                        RuleMode::Allow => {
                            origin == PolicyOrigin::Cli
                                && effective.app_policy_mode == AppPolicyMode::Denylist
                                && !effective.shields.mask_unknown_windows
                        }
                    }
            }
            Self::AddRegion(region) => {
                region.enabled
                    && (region.kind == RegionKind::Exclude
                        || !effective.regions.iter().any(|existing| {
                            existing.is_enabled_spotlight() && displays_overlap(&existing.display, &region.display)
                        }))
            }
            Self::SetShield(_, on) | Self::SetInputGate(_, on) | Self::SetCurtain(on) => *on,
            Self::AddSecretPatterns(_) | Self::AddPreset(_) | Self::AddDeniedHotkey(_) | Self::EndReveal(_) => true,
            Self::SetAppPolicyMode(mode) => *mode == AppPolicyMode::Allowlist,
            Self::SetMaskStyle(style) => *style == MaskStyle::SolidBlack,
            Self::SetLens(Some(_)) => origin == PolicyOrigin::Cli,
            Self::SetLens(None) => false,
            Self::SwitchProfile(..) => origin == PolicyOrigin::Cli,
            Self::RenameProfile(_) | Self::SetSecretPatterns(_) => false,
            Self::UpdateAppRule(_)
            | Self::PromoteRegion(_)
            | Self::RemoveAppRule(_)
            | Self::ExpireTemporary(_)
            | Self::Reveal(_)
            | Self::UpdateRegion(_)
            | Self::RemoveRegion(_)
            | Self::RemovePreset(_)
            | Self::RemoveDeniedHotkey(_) => false,
        }
    }

    /// Whether the edit can hide a pixel the stream showed. `false` only for edits that never can.
    fn may_add_protection(&self) -> bool {
        !matches!(
            self,
            Self::SetInputGate(..)
                | Self::AddDeniedHotkey(_)
                | Self::RemoveDeniedHotkey(_)
                | Self::RemovePreset(_)
                | Self::SetShield(_, false)
                | Self::SetCurtain(false)
                | Self::SetMaskStyle(_)
                | Self::SetAppPolicyMode(AppPolicyMode::Denylist)
                | Self::Reveal(_)
        )
    }

    fn weakened_lock(&self) -> Option<PolicyLock> {
        Some(match self {
            Self::UpdateAppRule(rule) => PolicyLock::AppRule(rule.id.clone()),
            Self::RemoveAppRule(id) => PolicyLock::AppRule(id.clone()),
            Self::UpdateRegion(region) => PolicyLock::Region(region.id.clone()),
            Self::PromoteRegion(id) | Self::RemoveRegion(id) => PolicyLock::Region(id.clone()),
            Self::SetShield(shield, false) => PolicyLock::Shield(*shield),
            Self::SetInputGate(gate, false) => PolicyLock::InputGate(*gate),
            Self::RemovePreset(preset) => PolicyLock::Preset(*preset),
            Self::RemoveDeniedHotkey(hotkey) => PolicyLock::DeniedHotkey(hotkey.clone()),
            Self::SetAppPolicyMode(AppPolicyMode::Denylist) => PolicyLock::AppPolicyMode,
            Self::SetMaskStyle(MaskStyle::OpaqueLabeled) => PolicyLock::MaskStyle,
            Self::SetLens(_) => PolicyLock::Lens,
            Self::SetCurtain(false) => PolicyLock::Curtain,
            Self::SwitchProfile(..) | Self::RenameProfile(_) => PolicyLock::Profile,
            Self::Reveal(reveal) => reveal.target().lock(),
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PolicyLock {
    Profile,
    Curtain,
    AppPolicyMode,
    MaskStyle,
    Lens,
    Shield(Shield),
    InputGate(InputGate),
    Preset(SensitiveAppPreset),
    DeniedHotkey(Hotkey),
    AppRule(String),
    Region(String),
}

impl fmt::Display for PolicyLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Profile => f.write_str("profile"),
            Self::Curtain => f.write_str("curtain"),
            Self::AppPolicyMode => f.write_str("app policy mode"),
            Self::MaskStyle => f.write_str("mask style"),
            Self::Lens => f.write_str("app lens"),
            Self::Shield(shield) => write!(f, "shield {}", shield.name()),
            Self::InputGate(gate) => write!(f, "input gate {}", gate.name()),
            Self::Preset(preset) => write!(f, "preset {}", preset.name()),
            Self::DeniedHotkey(hotkey) => write!(f, "denied hotkey {hotkey}"),
            Self::AppRule(id) => write!(f, "app rule {id}"),
            Self::Region(id) => write!(f, "region {id}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PolicyError {
    #[error("at most 16 custom secret patterns are allowed across the profile and session")]
    TooManySecretPatterns,
    #[error("a rule or region id is empty")]
    EmptyId,
    #[error("duplicate app rule id `{0}`")]
    DuplicateAppRule(String),
    #[error("duplicate region id `{0}`")]
    DuplicateRegion(String),
    #[error("no app rule has id `{0}`")]
    UnknownAppRule(String),
    #[error("no region has id `{0}`")]
    UnknownRegion(String),
    #[error("app rule `{0}` has no matcher")]
    EmptyMatcher(String),
    #[error("app rule `{id}` has an empty `{field}` matcher")]
    EmptyMatcherField { id: String, field: &'static str },
    #[error("region `{0}` names an empty display")]
    EmptyDisplay(String),
    #[error("region `{0}` overrides a saved region and can only do so for the whole session")]
    TemporaryOverride(String),
    #[error("region rect {0:?} must be finite, inside [0, 1] and non-empty")]
    InvalidRect([f64; 4]),
    #[error("invalid hotkey `{hotkey}`: {reason}")]
    InvalidHotkey { hotkey: String, reason: &'static str },
    #[error("invalid saved lens: {0}")]
    InvalidLens(&'static str),
    #[error("{origin} edits cannot add entries with that scope")]
    ScopeMismatch { origin: PolicyOrigin },
    #[error("that mask is off or gone, so it hides nothing to reveal")]
    NothingToReveal,
    #[error("the policy revision counter is exhausted")]
    RevisionExhausted,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PolicyRefusal {
    #[error("unlock the screen and wait for the screen lock monitor before resuming")]
    ScreenLocked,
    #[error("locked by a command-line flag: {0}")]
    Locked(PolicyLock),
    #[error("this desktop does not report which window has focus; reveal the mask for a set time instead")]
    FocusUntracked,
    #[error("{0} edits may only add session-scoped restrictions")]
    RestrictOnly(PolicyOrigin),
    #[error(transparent)]
    Invalid(#[from] PolicyError),
}

#[derive(Debug, Clone, PartialEq, Default)]
struct PolicyOverlay {
    app_policy_mode: Option<AppPolicyMode>,
    mask_style: Option<MaskStyle>,
    lens: Option<Option<ProfileLens>>,
    secret_patterns: SecretPatterns,
    shields: BTreeMap<Shield, bool>,
    input_gates: BTreeMap<InputGate, bool>,
    presets: BTreeMap<SensitiveAppPreset, bool>,
    denied_hotkeys: BTreeMap<Hotkey, bool>,
    app_rules: Vec<AppRule>,
    removed_app_rules: BTreeSet<String>,
    regions: Vec<RegionMask>,
    removed_regions: BTreeSet<String>,
}

impl PolicyOverlay {
    fn apply_to(&self, policy: &mut PrivacyPolicy) {
        if let Some(mode) = self.app_policy_mode {
            policy.app_policy_mode = mode;
        }
        if let Some(style) = self.mask_style {
            policy.mask_style = style;
        }
        if let Some(lens) = &self.lens {
            policy.lens = lens.clone();
        }
        policy.secret_patterns.extend(&self.secret_patterns);
        for (&shield, &on) in &self.shields {
            policy.shields.set(shield, on);
        }
        for (&gate, &on) in &self.input_gates {
            policy.input_gates.set(gate, on);
        }
        for (&preset, &on) in &self.presets {
            toggle_member(&mut policy.presets, preset, on);
        }
        for (hotkey, &on) in &self.denied_hotkeys {
            toggle_member(&mut policy.input_gates.denied_hotkeys, hotkey.clone(), on);
        }
        policy.app_rules.retain(|rule| !self.removed_app_rules.contains(&rule.id));
        policy.app_rules.extend(self.app_rules.iter().cloned());
        policy.regions.retain(|region| !self.removed_regions.contains(&region.id));
        policy.regions.extend(self.regions.iter().cloned());
    }

    fn edit(&mut self, edit: PolicyEdit, effective: &PrivacyPolicy) -> Result<(), PolicyError> {
        match edit {
            PolicyEdit::AddAppRule(rule) => {
                if effective.has_app_rule(&rule.id) {
                    return Err(PolicyError::DuplicateAppRule(rule.id));
                }
                self.app_rules.push(rule);
            }
            PolicyEdit::UpdateAppRule(rule) => replace_rule(&mut self.app_rules, rule)?,
            PolicyEdit::PromoteRegion(_) => return Err(PolicyError::ScopeMismatch { origin: PolicyOrigin::Session }),
            PolicyEdit::RemoveAppRule(id) => {
                if let Some(index) = self.app_rules.iter().position(|rule| rule.id == id) {
                    self.app_rules.remove(index);
                } else if effective.has_app_rule(&id) {
                    self.removed_app_rules.insert(id);
                } else {
                    return Err(PolicyError::UnknownAppRule(id));
                }
            }
            PolicyEdit::AddRegion(region) => {
                if effective.has_region(&region.id) {
                    return Err(PolicyError::DuplicateRegion(region.id));
                }
                self.regions.push(region);
            }
            PolicyEdit::UpdateRegion(region) => {
                let own = self.regions.iter().any(|existing| existing.id == region.id);
                let shadows_lower = !own || self.removed_regions.contains(&region.id);
                if shadows_lower && matches!(region.scope, RuleScope::TemporaryUntil(_)) {
                    return Err(PolicyError::TemporaryOverride(region.id));
                }
                if let Some(slot) = self.regions.iter_mut().find(|existing| existing.id == region.id) {
                    *slot = region;
                } else if effective.has_region(&region.id) {
                    self.removed_regions.insert(region.id.clone());
                    self.regions.push(region);
                } else {
                    return Err(PolicyError::UnknownRegion(region.id));
                }
            }
            PolicyEdit::RemoveRegion(id) => {
                if let Some(index) = self.regions.iter().position(|region| region.id == id) {
                    self.regions.remove(index);
                } else if effective.has_region(&id) {
                    self.removed_regions.insert(id);
                } else {
                    return Err(PolicyError::UnknownRegion(id));
                }
            }
            PolicyEdit::AddSecretPatterns(patterns) => self.secret_patterns.extend(&patterns),
            PolicyEdit::SetSecretPatterns(patterns) => self.secret_patterns = patterns,
            PolicyEdit::SetShield(shield, on) => {
                self.shields.insert(shield, on);
            }
            PolicyEdit::SetInputGate(gate, on) => {
                self.input_gates.insert(gate, on);
            }
            PolicyEdit::AddPreset(preset) => {
                self.presets.insert(preset, true);
            }
            PolicyEdit::RemovePreset(preset) => {
                if effective.presets.contains(&preset) {
                    self.presets.insert(preset, false);
                }
            }
            PolicyEdit::AddDeniedHotkey(hotkey) => {
                self.denied_hotkeys.insert(hotkey, true);
            }
            PolicyEdit::RemoveDeniedHotkey(hotkey) => {
                if effective.input_gates.denied_hotkeys.contains(&hotkey) {
                    self.denied_hotkeys.insert(hotkey, false);
                }
            }
            PolicyEdit::SetAppPolicyMode(mode) => self.app_policy_mode = Some(mode),
            PolicyEdit::SetMaskStyle(style) => self.mask_style = Some(style),
            PolicyEdit::SetLens(lens) => self.lens = Some(lens),
            PolicyEdit::SetCurtain(_)
            | PolicyEdit::SwitchProfile(..)
            | PolicyEdit::RenameProfile(_)
            | PolicyEdit::ExpireTemporary(_)
            | PolicyEdit::Reveal(_)
            | PolicyEdit::EndReveal(_) => {}
        }
        Ok(())
    }

    fn expire(&mut self, now: Instant) {
        self.app_rules.retain(|rule| rule.scope.is_active(now));
        self.regions.retain(|region| region.scope.is_active(now));
    }

    fn forget_saved_overrides(&mut self) {
        let removed_regions = std::mem::take(&mut self.removed_regions);
        self.regions.retain(|region| !removed_regions.contains(&region.id));
        self.removed_app_rules.clear();
        self.lens = None;
    }

    fn locks(&self) -> impl Iterator<Item = PolicyLock> + '_ {
        let mode = self.app_policy_mode.map(|_| PolicyLock::AppPolicyMode);
        let style = self.mask_style.map(|_| PolicyLock::MaskStyle);
        let lens = self.lens.as_ref().map(|_| PolicyLock::Lens);
        mode.into_iter()
            .chain(style)
            .chain(lens)
            .chain(self.shields.keys().map(|&shield| PolicyLock::Shield(shield)))
            .chain(self.input_gates.keys().map(|&gate| PolicyLock::InputGate(gate)))
            .chain(self.presets.keys().map(|&preset| PolicyLock::Preset(preset)))
            .chain(self.denied_hotkeys.keys().map(|hotkey| PolicyLock::DeniedHotkey(hotkey.clone())))
            .chain(self.app_rules.iter().map(|rule| PolicyLock::AppRule(rule.id.clone())))
            .chain(self.regions.iter().map(|region| PolicyLock::Region(region.id.clone())))
    }
}

fn replace_rule(rules: &mut [AppRule], rule: AppRule) -> Result<(), PolicyError> {
    let slot =
        rules.iter_mut().find(|r| r.id == rule.id).ok_or_else(|| PolicyError::UnknownAppRule(rule.id.clone()))?;
    *slot = rule;
    Ok(())
}

fn toggle_member<T: Ord>(set: &mut BTreeSet<T>, member: T, on: bool) {
    if on {
        set.insert(member);
    } else {
        set.remove(&member);
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
struct Layers {
    active_profile: PrivacyProfile,
    profile: PrivacyPolicy,
    session: PolicyOverlay,
    cli: PolicyOverlay,
    profile_locked: bool,
    curtain_active: bool,
    curtain_locked: bool,
    reveals: Vec<Reveal>,
}

impl Layers {
    fn effective(&self) -> Result<PrivacyPolicy, PolicyError> {
        let mut policy = self.profile.clone();
        self.session.apply_to(&mut policy);
        self.cli.apply_to(&mut policy);
        policy.validate()?;
        Ok(policy)
    }

    fn locks(&self) -> BTreeSet<PolicyLock> {
        let profile = self.profile_locked.then_some(PolicyLock::Profile);
        let curtain = self.curtain_locked.then_some(PolicyLock::Curtain);
        profile.into_iter().chain(curtain).chain(self.cli.locks()).collect()
    }

    fn apply(&mut self, edit: PolicyEdit, origin: PolicyOrigin, effective: &PrivacyPolicy) -> Result<(), PolicyError> {
        match edit {
            PolicyEdit::SetCurtain(on) => {
                self.curtain_active = on;
                self.curtain_locked |= origin == PolicyOrigin::Cli;
                if on {
                    self.reveals.clear();
                }
            }
            PolicyEdit::RenameProfile(name) => self.active_profile = name,
            PolicyEdit::SwitchProfile(profile, policy) => {
                self.active_profile = profile;
                self.profile = *policy;
                self.profile_locked |= origin == PolicyOrigin::Cli;
                self.session.forget_saved_overrides();
                self.reveals.clear();
            }
            PolicyEdit::ExpireTemporary(now) => {
                self.session.expire(now);
                self.cli.expire(now);
                self.reveals.retain(|reveal| !reveal.lapsed(now));
            }
            PolicyEdit::Reveal(reveal) => {
                if !reveal.target().masks_in(effective) {
                    return Err(PolicyError::NothingToReveal);
                }
                self.reveals.retain(|other| other.target() != reveal.target());
                self.reveals.push(reveal);
            }
            PolicyEdit::EndReveal(target) => self.reveals.retain(|reveal| *reveal.target() != target),
            edit => match origin {
                PolicyOrigin::Profile => self.edit_profile(edit, effective)?,
                PolicyOrigin::Session | PolicyOrigin::Mcp => self.session.edit(edit, effective)?,
                PolicyOrigin::Cli => self.cli.edit(edit, effective)?,
            },
        }
        Ok(())
    }

    fn edit_profile(&mut self, edit: PolicyEdit, effective: &PrivacyPolicy) -> Result<(), PolicyError> {
        let (profile, session) = (&mut self.profile, &mut self.session);
        match edit {
            PolicyEdit::AddAppRule(rule) => {
                if profile.has_app_rule(&rule.id) || effective.has_app_rule(&rule.id) {
                    return Err(PolicyError::DuplicateAppRule(rule.id));
                }
                session.removed_app_rules.remove(&rule.id);
                profile.app_rules.push(rule);
            }
            PolicyEdit::UpdateAppRule(rule) => {
                session.removed_app_rules.remove(&rule.id);
                replace_rule(&mut profile.app_rules, rule)?;
            }
            PolicyEdit::RemoveAppRule(id) => {
                let index = profile.app_rules.iter().position(|rule| rule.id == id);
                let index = index.ok_or_else(|| PolicyError::UnknownAppRule(id.clone()))?;
                profile.app_rules.remove(index);
                session.removed_app_rules.remove(&id);
                session.app_rules.retain(|rule| rule.id != id);
            }
            PolicyEdit::AddRegion(region) => {
                if profile.has_region(&region.id) || effective.has_region(&region.id) {
                    return Err(PolicyError::DuplicateRegion(region.id));
                }
                session.removed_regions.remove(&region.id);
                profile.regions.push(region);
            }
            PolicyEdit::PromoteRegion(id) => {
                let index = session
                    .regions
                    .iter()
                    .position(|r| r.id == id && r.scope.is_active(Instant::now()))
                    .ok_or_else(|| PolicyError::UnknownRegion(id.clone()))?;
                let mut region = session.regions.remove(index);
                region.scope = RuleScope::Persistent;
                session.removed_regions.remove(&id);
                if let Some(saved) = profile.regions.iter_mut().find(|saved| saved.id == id) {
                    *saved = region;
                } else {
                    profile.regions.push(region);
                }
            }
            PolicyEdit::UpdateRegion(region) => {
                let slot = profile.regions.iter_mut().find(|existing| existing.id == region.id);
                let slot = slot.ok_or_else(|| PolicyError::UnknownRegion(region.id.clone()))?;
                session.removed_regions.remove(&region.id);
                session.regions.retain(|existing| existing.id != region.id);
                *slot = region;
            }
            PolicyEdit::RemoveRegion(id) => {
                let index = profile.regions.iter().position(|region| region.id == id);
                let index = index.ok_or_else(|| PolicyError::UnknownRegion(id.clone()))?;
                profile.regions.remove(index);
                session.removed_regions.remove(&id);
                session.regions.retain(|region| region.id != id);
            }
            PolicyEdit::AddSecretPatterns(patterns) => profile.secret_patterns.extend(&patterns),
            PolicyEdit::SetSecretPatterns(patterns) => profile.secret_patterns = patterns,
            PolicyEdit::SetShield(shield, on) => {
                profile.shields.set(shield, on);
                session.shields.remove(&shield);
            }
            PolicyEdit::SetInputGate(gate, on) => {
                profile.input_gates.set(gate, on);
                session.input_gates.remove(&gate);
            }
            PolicyEdit::AddPreset(preset) => {
                profile.presets.insert(preset);
                session.presets.remove(&preset);
            }
            PolicyEdit::RemovePreset(preset) => {
                profile.presets.remove(&preset);
                session.presets.remove(&preset);
            }
            PolicyEdit::AddDeniedHotkey(hotkey) => {
                session.denied_hotkeys.remove(&hotkey);
                profile.input_gates.denied_hotkeys.insert(hotkey);
            }
            PolicyEdit::RemoveDeniedHotkey(hotkey) => {
                session.denied_hotkeys.remove(&hotkey);
                profile.input_gates.denied_hotkeys.remove(&hotkey);
            }
            PolicyEdit::SetAppPolicyMode(mode) => {
                profile.app_policy_mode = mode;
                session.app_policy_mode = None;
            }
            PolicyEdit::SetMaskStyle(style) => {
                profile.mask_style = style;
                session.mask_style = None;
            }
            PolicyEdit::SetLens(lens) => {
                profile.lens = lens;
                session.lens = None;
            }
            PolicyEdit::SetCurtain(_)
            | PolicyEdit::SwitchProfile(..)
            | PolicyEdit::RenameProfile(_)
            | PolicyEdit::ExpireTemporary(_)
            | PolicyEdit::Reveal(_)
            | PolicyEdit::EndReveal(_) => {}
        }
        Ok(())
    }
}

/// One immutable published version of the policy. `policy()` is the effective policy every consumer
/// enforces; `persistent_policy()` is the active profile's saved layer, without session overrides or
/// command-line restrictions.
#[derive(Debug, Clone, PartialEq)]
pub struct PrivacyPolicyState {
    revision: u64,
    policy: PrivacyPolicy,
    locks: BTreeSet<PolicyLock>,
    layers: Layers,
    masks_pixels: bool,
    resumed_at: Option<Instant>,
    mic_resumed_at: Option<Instant>,
}

impl PrivacyPolicyState {
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn policy(&self) -> &PrivacyPolicy {
        &self.policy
    }

    pub fn persistent_policy(&self) -> &PrivacyPolicy {
        &self.layers.profile
    }

    pub fn active_profile(&self) -> PrivacyProfile {
        self.layers.active_profile.clone()
    }

    /// Where the effective `policy().lens` came from, if it came from a CLI flag or saved profile.
    pub fn lens_source(&self) -> Option<LensSource> {
        if self.layers.cli.lens.as_ref().is_some_and(Option::is_some) {
            Some(LensSource::Flag)
        } else if self.layers.session.lens.is_some() {
            None
        } else if self.layers.profile.lens.is_some() {
            Some(LensSource::Profile)
        } else {
            None
        }
    }

    pub fn curtain_active(&self) -> bool {
        self.layers.curtain_active
    }

    /// When the curtain was last lowered.
    pub fn resumed_at(&self) -> Option<Instant> {
        self.resumed_at
    }

    fn curtain_mutes_mic(&self) -> bool {
        self.curtain_active() && self.policy.shields.mute_mic_on_curtain
    }

    pub fn locks(&self) -> &BTreeSet<PolicyLock> {
        &self.locks
    }

    pub fn is_locked(&self, lock: &PolicyLock) -> bool {
        self.locks.contains(lock)
    }

    /// Whether anything in this state can hide a pixel. When `false`, the masker has nothing to do.
    pub fn masks_pixels(&self) -> bool {
        self.masks_pixels
    }

    fn build(revision: u64, layers: Layers) -> Result<Self, PolicyError> {
        let policy = layers.effective()?;
        let masks_pixels = layers.curtain_active || policy.masks_pixels(Instant::now());
        Ok(Self {
            revision,
            policy,
            locks: layers.locks(),
            layers,
            masks_pixels,
            resumed_at: None,
            mic_resumed_at: None,
        })
    }

    fn next(&self, edit: PolicyEdit, origin: PolicyOrigin) -> Result<Option<Self>, PolicyRefusal> {
        edit.validate()?;
        if let Some(scope) = edit.added_scope() {
            let allowed = match origin {
                PolicyOrigin::Profile => scope == RuleScope::Persistent,
                PolicyOrigin::Session => scope != RuleScope::Persistent,
                PolicyOrigin::Mcp | PolicyOrigin::Cli => scope == RuleScope::Session,
            };
            if !allowed && origin.restrict_only() {
                return Err(PolicyRefusal::RestrictOnly(origin));
            }
            if !allowed {
                return Err(PolicyError::ScopeMismatch { origin }.into());
            }
        }
        if origin.restrict_only() && !edit.only_restricts(origin, &self.policy) {
            return Err(PolicyRefusal::RestrictOnly(origin));
        }
        if origin != PolicyOrigin::Cli
            && let Some(lock) = edit.weakened_lock().filter(|lock| self.is_locked(lock))
        {
            return Err(PolicyRefusal::Locked(lock));
        }
        let checks_cli_widening = origin != PolicyOrigin::Cli || matches!(edit, PolicyEdit::SwitchProfile(..));
        let mut layers = self.layers.clone();
        layers.apply(edit, origin, &self.policy)?;
        if layers == self.layers && layers.active_profile.name() == self.layers.active_profile.name() {
            return Ok(None);
        }
        let next = self.succeed(layers)?;
        if checks_cli_widening {
            next.check_cli_widening(&self.policy)?;
        }
        Ok(Some(next))
    }

    /// The state that publishes `layers` after this one.
    fn succeed(&self, layers: Layers) -> Result<Self, PolicyError> {
        let revision = self.revision.checked_add(1).ok_or(PolicyError::RevisionExhausted)?;
        let mut next = Self::build(revision, layers)?;
        let Self { policy, layers, locks, .. } = &mut next;
        layers.reveals.retain(|reveal| {
            reveal.target().unchanged(&self.policy, policy) && !locks.contains(&reveal.target().lock())
        });
        next.resumed_at =
            if self.curtain_active() && !next.curtain_active() { Some(Instant::now()) } else { self.resumed_at };
        next.mic_resumed_at = if self.curtain_mutes_mic() && !next.curtain_mutes_mic() {
            Some(Instant::now())
        } else {
            self.mic_resumed_at
        };
        Ok(next)
    }

    pub fn spotlight_lock(&self, region: &RegionMask) -> Option<PolicyLock> {
        if region.kind != RegionKind::Spotlight {
            return None;
        }
        self.layers
            .cli
            .regions
            .iter()
            .find(|locked| locked.is_enabled_spotlight() && displays_overlap(&region.display, &locked.display))
            .map(|locked| PolicyLock::Region(locked.id.clone()))
    }

    fn check_cli_widening(&self, previous: &PrivacyPolicy) -> Result<(), PolicyRefusal> {
        if self.layers.cli.app_policy_mode.is_some() {
            let mut allow_rules =
                self.policy.app_rules.iter().filter(|rule| rule.enabled && rule.mode == RuleMode::Allow);
            if allow_rules.any(|rule| !previous.app_rules.contains(rule)) {
                return Err(PolicyRefusal::Locked(PolicyLock::AppPolicyMode));
            }
        }
        for region in &self.policy.regions {
            if region.is_enabled_spotlight()
                && let Some(lock) = self.spotlight_lock(region)
                && !previous.regions.contains(region)
            {
                return Err(PolicyRefusal::Locked(lock));
            }
        }
        Ok(())
    }
}

/// Publishes the current [`PrivacyPolicyState`]. Readers clone the `Arc` and take no lock; writers
/// serialize on one lock, build the next state from the current one and swap it in whole, then
/// raise the protection epoch when the edit can add protection.
#[derive(Clone)]
pub struct PrivacyPolicyHandle {
    inner: Arc<HandleInner>,
}

/// Runs each time the curtain rises, on the thread that raised it, with the policy's writer
/// lock held: it must return at once and never edit the policy.
pub type CurtainHook = dyn Fn() + Send + Sync;

struct HandleInner {
    current: ArcSwap<PrivacyPolicyState>,
    writer: Mutex<()>,
    health: PrivacyHealth,
    lock: lock::LockMonitor,
    curtain_hooks: Mutex<Vec<Weak<CurtainHook>>>,
    guards: ArcSwap<ScreenGuards>,
}

impl PrivacyPolicyHandle {
    pub fn new(profile: PrivacyProfile, policy: PrivacyPolicy) -> Result<Self, PolicyError> {
        policy.validate_profile_layer()?;
        let layers = Layers { active_profile: profile, profile: policy, ..Layers::default() };
        Ok(Self::from_state(PrivacyPolicyState::build(0, layers)?))
    }

    fn from_state(state: PrivacyPolicyState) -> Self {
        let inner = HandleInner {
            current: ArcSwap::from_pointee(state),
            writer: Mutex::new(()),
            health: PrivacyHealth::default(),
            lock: lock::LockMonitor::default(),
            curtain_hooks: Mutex::default(),
            guards: ArcSwap::default(),
        };
        Self { inner: Arc::new(inner) }
    }

    pub fn load(&self) -> Arc<PrivacyPolicyState> {
        self.inner.current.load_full()
    }

    /// Whether both handles publish the same policy.
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn health(&self) -> &PrivacyHealth {
        &self.inner.health
    }

    /// Calls `hook` each time the curtain rises, until the last clone of `hook` is dropped.
    pub fn on_curtain_raised(&self, hook: &Arc<CurtainHook>) {
        let mut hooks = self.inner.curtain_hooks.lock().unwrap_or_else(PoisonError::into_inner);
        hooks.retain(|hook| hook.strong_count() > 0);
        hooks.push(Arc::downgrade(hook));
    }

    fn curtain_raised(&self) {
        let hooks = self.inner.curtain_hooks.lock().unwrap_or_else(PoisonError::into_inner).clone();
        for hook in hooks.iter().filter_map(Weak::upgrade) {
            hook();
        }
    }

    /// Applies one edit and returns the revision now published. An edit that changes nothing keeps
    /// the current revision; a refused edit publishes nothing.
    pub fn update(&self, edit: PolicyEdit, origin: PolicyOrigin) -> Result<u64, PolicyRefusal> {
        let _writer = self.inner.writer.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(edit, PolicyEdit::SetCurtain(false))
            && self.load().policy().shields.blank_on_screen_lock
            && self.lock_state(sources::MIN_STALE_AFTER) != Ok(false)
        {
            return Err(PolicyRefusal::ScreenLocked);
        }
        self.update_locked(edit, origin)
    }

    fn update_locked(&self, edit: PolicyEdit, origin: PolicyOrigin) -> Result<u64, PolicyRefusal> {
        let current = self.inner.current.load_full();
        let grows = edit.may_add_protection();
        match current.next(edit, origin)? {
            Some(next) => {
                let revision = next.revision;
                let raised = !current.curtain_active() && next.curtain_active();
                self.inner.current.store(Arc::new(next));
                if grows {
                    self.inner.health.raise_protect_epoch();
                }
                if raised {
                    self.curtain_raised();
                }
                Ok(revision)
            }
            None => Ok(current.revision),
        }
    }
}

impl Default for PrivacyPolicyHandle {
    fn default() -> Self {
        let layers = Layers::default();
        let state = PrivacyPolicyState {
            revision: 0,
            policy: PrivacyPolicy::default(),
            locks: BTreeSet::new(),
            layers,
            masks_pixels: false,
            resumed_at: None,
            mic_resumed_at: None,
        };
        Self::from_state(state)
    }
}

impl fmt::Debug for PrivacyPolicyHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrivacyPolicyHandle").field("revision", &self.load().revision).finish()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn matcher(field: MatchField, value: &str) -> AppMatch {
        let value = Some(value.to_owned());
        match field {
            MatchField::AppId => AppMatch { app_id: value, ..AppMatch::default() },
            MatchField::WmClass => AppMatch { wm_class: value, ..AppMatch::default() },
            MatchField::Executable => AppMatch { executable: value, ..AppMatch::default() },
            MatchField::BundleId => AppMatch { bundle_id: value, ..AppMatch::default() },
            MatchField::TitleGlob => AppMatch { title_glob: value, ..AppMatch::default() },
        }
    }

    fn rule(id: &str, mode: RuleMode, matcher: AppMatch, scope: RuleScope) -> AppRule {
        AppRule { enabled: true, id: id.into(), label: format!("{id} label"), mode, matcher, scope }
    }

    fn region(id: &str, kind: RegionKind, display: Option<&str>, rect: [f64; 4], scope: RuleScope) -> RegionMask {
        RegionMask {
            id: id.into(),
            label: id.into(),
            kind,
            display: display.map(str::to_owned),
            rect: NormalizedRect::try_from(rect).unwrap(),
            enabled: true,
            scope,
        }
    }

    fn hotkey(text: &str) -> Hotkey {
        Hotkey::parse(text).unwrap()
    }

    fn window<'a>(app_id: &'a str, title: &'a str) -> WindowIdentity<'a> {
        WindowIdentity { app_id: Some(app_id), title: Some(title), ..WindowIdentity::default() }
    }

    fn handle(policy: PrivacyPolicy) -> PrivacyPolicyHandle {
        PrivacyPolicyHandle::new(PrivacyProfile::Default, policy).unwrap()
    }

    #[test]
    fn identity_matchers_ignore_ascii_case_and_accept_class_or_instance() {
        let x11 = WindowIdentity {
            wm_class: Some("KeePassXC"),
            wm_instance: Some("keepassxc"),
            bundle_id: Some("ORG.example.App"),
            ..WindowIdentity::default()
        };
        assert!(matcher(MatchField::WmClass, "keepassxc").matches(&x11));
        assert!(matcher(MatchField::WmClass, "KEEPASSXC").matches(&x11));
        assert!(matcher(MatchField::BundleId, "org.example.app").matches(&x11));
        assert!(!matcher(MatchField::AppId, "keepassxc").matches(&x11));
        assert!(matcher(MatchField::AppId, "org.Example.Vault").matches(&window("org.example.vault", "")));
    }

    #[test]
    fn executable_matcher_compares_file_names_unless_it_names_a_path() {
        let linux = WindowIdentity { executable: Some("/usr/bin/keepassxc"), ..WindowIdentity::default() };
        let windows = WindowIdentity { executable: Some(r"C:\Apps\KeePass.EXE"), ..WindowIdentity::default() };
        assert!(matcher(MatchField::Executable, "keepassxc").matches(&linux));
        assert!(matcher(MatchField::Executable, "/usr/bin/keepassxc").matches(&linux));
        assert!(!matcher(MatchField::Executable, "/opt/bin/keepassxc").matches(&linux));
        assert!(!matcher(MatchField::Executable, "keepass").matches(&linux));
        assert!(matcher(MatchField::Executable, "KeePass.exe").matches(&windows));
    }

    #[test]
    fn title_glob_is_case_insensitive_with_star_and_question_mark() {
        let cases = [
            ("*Private Browsing*", "Inbox - Mozilla Firefox Private Browsing", true),
            ("*private browsing*", "Inbox - Mozilla Firefox PRIVATE BROWSING", true),
            ("*Incognito*", "New Tab - Google Chrome (Incognito)", true),
            ("*.env*", "app/.env.local - Editor", true),
            ("*Bank*", "My bank statement", true),
            ("*Bank*", "Banner", false),
            ("Report-??.pdf", "report-07.pdf", true),
            ("Report-??.pdf", "report-7.pdf", false),
            ("a*b*c", "aXbYbZc", true),
            ("a*b*c", "aXbYbZ", false),
            ("*", "", true),
            ("?", "", false),
            ("ÉCRAN*", "écran partagé", true),
            ("*ΟΣ*", "ΟΣΑ", true),
            ("*ΟΔΟΣ*", "η οδος", true),
        ];
        for (pattern, title, expected) in cases {
            let identity = WindowIdentity { title: Some(title), ..WindowIdentity::default() };
            assert_eq!(matcher(MatchField::TitleGlob, pattern).matches(&identity), expected, "{pattern} vs {title}");
        }
        assert!(!matcher(MatchField::TitleGlob, "*").matches(&WindowIdentity::default()));
    }

    #[test]
    fn a_rule_matches_only_when_every_matcher_matches() {
        let both = AppMatch {
            app_id: Some("org.mozilla.firefox".into()),
            title_glob: Some("*Bank*".into()),
            ..AppMatch::default()
        };
        assert!(both.matches(&window("org.mozilla.firefox", "My Bank - Firefox")));
        assert!(!both.matches(&window("org.mozilla.firefox", "News - Firefox")));
        assert!(!both.matches(&window("org.chromium.Chromium", "My Bank - Chromium")));
        assert!(!AppMatch::default().matches(&window("org.mozilla.firefox", "My Bank")));
    }

    #[test]
    fn deny_beats_allow_whatever_the_rule_order() {
        let firefox = matcher(MatchField::AppId, "org.mozilla.firefox");
        let private = matcher(MatchField::TitleGlob, "*Private Browsing*");
        for rules in [
            vec![
                rule("allow", RuleMode::Allow, firefox.clone(), RuleScope::Persistent),
                rule("deny", RuleMode::Deny, private.clone(), RuleScope::Persistent),
            ],
            vec![
                rule("deny", RuleMode::Deny, private.clone(), RuleScope::Persistent),
                rule("allow", RuleMode::Allow, firefox.clone(), RuleScope::Persistent),
            ],
        ] {
            let policy =
                PrivacyPolicy { app_policy_mode: AppPolicyMode::Allowlist, app_rules: rules, ..Default::default() };
            let now = Instant::now();
            let decision = policy.app_decision(&window("org.mozilla.firefox", "Mail - Private Browsing"), now);
            assert!(matches!(decision, AppDecision::Denied(DenyMatch::Rule(r)) if r.id == "deny"), "{decision:?}");
            assert_eq!(policy.app_decision(&window("org.mozilla.firefox", "Mail"), now), AppDecision::Allowed);
            assert_eq!(policy.app_decision(&window("org.gnome.Terminal", "bash"), now), AppDecision::NotAllowlisted);
        }
    }

    #[test]
    fn presets_deny_even_explicitly_allowed_apps() {
        let policy = PrivacyPolicy {
            app_policy_mode: AppPolicyMode::Allowlist,
            presets: BTreeSet::from([SensitiveAppPreset::PasswordManagers]),
            app_rules: vec![rule(
                "allow",
                RuleMode::Allow,
                matcher(MatchField::AppId, "org.keepassxc.KeePassXC"),
                RuleScope::Persistent,
            )],
            ..Default::default()
        };
        let decision = policy.app_decision(&window("org.keepassxc.KeePassXC", "Vault"), Instant::now());
        assert_eq!(decision, AppDecision::Denied(DenyMatch::Preset(SensitiveAppPreset::PasswordManagers)));
        assert_eq!(DenyMatch::Preset(SensitiveAppPreset::PasswordManagers).label(), "Password manager");
    }

    #[test]
    fn denylist_mode_ignores_allow_rules() {
        let policy = PrivacyPolicy {
            app_rules: vec![
                rule("allow", RuleMode::Allow, matcher(MatchField::AppId, "org.gnome.Terminal"), RuleScope::Persistent),
                rule("deny", RuleMode::Deny, matcher(MatchField::AppId, "org.example.Vault"), RuleScope::Persistent),
            ],
            ..Default::default()
        };
        let now = Instant::now();
        assert_eq!(policy.app_decision(&window("org.gnome.Calculator", ""), now), AppDecision::Allowed);
        assert!(policy.app_decision(&window("org.example.Vault", ""), now).is_protected());
    }

    #[test]
    fn expired_temporary_rules_stop_matching() {
        let start = Instant::now();
        let until = RuleScope::TemporaryUntil(start + Duration::from_secs(60));
        let policy = PrivacyPolicy {
            app_rules: vec![rule("brief", RuleMode::Deny, matcher(MatchField::AppId, "org.example.Chat"), until)],
            ..Default::default()
        };
        let chat = window("org.example.Chat", "");
        assert!(policy.app_decision(&chat, start).is_protected());
        assert_eq!(policy.app_decision(&chat, start + Duration::from_secs(60)), AppDecision::Allowed);
    }

    #[test]
    fn region_rects_reject_nan_infinite_negative_empty_and_overflowing_values() {
        let invalid = [
            [f64::NAN, 0.0, 0.5, 0.5],
            [0.0, 0.0, f64::INFINITY, 0.5],
            [-0.1, 0.0, 0.5, 0.5],
            [0.0, -0.1, 0.5, 0.5],
            [0.0, 0.0, 0.0, 0.5],
            [0.0, 0.0, 0.5, 0.0],
            [0.0, 0.0, -0.5, 0.5],
            [0.6, 0.0, 0.5, 0.5],
            [0.0, 0.75, 0.5, 0.5],
            [1.0, 1.0, 0.0, 0.0],
        ];
        for rect in invalid {
            assert!(matches!(NormalizedRect::try_from(rect), Err(PolicyError::InvalidRect(_))), "{rect:?}");
        }
        for rect in [[0.0, 0.0, 1.0, 1.0], [0.75, 0.0, 0.25, 0.4], [0.7, 0.7, 0.3, 0.3]] {
            assert_eq!(<[f64; 4]>::from(NormalizedRect::try_from(rect).unwrap()), rect);
        }
        let rounded = NormalizedRect::new(0.5, 0.1, 0.500_000_000_5, 0.9).unwrap();
        assert!(rounded.x() + rounded.width() <= 1.0 && rounded.y() + rounded.height() <= 1.0, "{rounded:?}");
        for rect in [[1.0, 0.0, 0.000_000_000_5, 0.1], [0.0, 1.0, 0.1, 0.000_000_000_5]] {
            assert!(matches!(NormalizedRect::try_from(rect), Err(PolicyError::InvalidRect(_))), "{rect:?}");
        }
        for x in [0.1, 0.2, 0.3, 1.0 / 3.0, 0.45, 0.6, 0.7] {
            let rect = NormalizedRect::new(x, 0.0, (1.0 - x) + 1e-12, 1.0).unwrap();
            assert!(rect.x() + rect.width() <= 1.0, "{rect:?}");
        }
    }

    #[test]
    fn region_json_with_an_invalid_rect_fails_to_load() {
        let json = r#"{ "id": "z", "label": "Z", "kind": "exclude", "rect": [-0.1, 0.0, 0.5, 0.5] }"#;
        let error = serde_json::from_str::<RegionMask>(json).unwrap_err().to_string();
        assert!(error.contains("finite, inside [0, 1] and non-empty"), "{error}");
        let json = r#"{ "id": "z", "label": "Z", "kind": "exclude", "rect": [0.0, 0.0, 0.5] }"#;
        assert!(serde_json::from_str::<RegionMask>(json).is_err());
        let json = r#"{ "id": "z", "label": "Z", "kind": "spotlight", "rect": [0.1, 0.1, 0.5, 0.5] }"#;
        let loaded: RegionMask = serde_json::from_str(json).unwrap();
        assert!(loaded.enabled && loaded.display.is_none() && loaded.scope == RuleScope::Persistent);
    }

    #[test]
    fn hotkeys_normalize_modifier_and_key_aliases() {
        let same = [
            ("ctrl+alt+delete", "Control + Alt + Del"),
            ("ctrl+alt+delete", "alt+ctrl+delete"),
            ("super+l", "win+L"),
            ("super+l", "Meta+l"),
            ("alt+tab", "option+Tab"),
            ("cmd+q", "Command+Q"),
            ("ctrl+shift+escape", "shift+control+esc"),
            ("ctrl+enter", "ctrl+Return"),
            ("ctrl+plus", "Ctrl+Plus"),
            ("ctrl+space", "ctrl+ "),
            ("super+pageup", "super+page_up"),
            ("printscreen", "PrtSc"),
            ("super", "Win"),
        ];
        for (canonical, alias) in same {
            assert_eq!(hotkey(alias), hotkey(canonical), "{alias}");
            assert_eq!(hotkey(alias).to_string(), canonical, "{alias}");
            assert_eq!(hotkey(&hotkey(alias).to_string()), hotkey(alias), "{alias}");
        }
        assert_eq!(Hotkey::from_keys(["ctrl", "+"]).unwrap(), hotkey("ctrl+plus"));
        assert_ne!(hotkey("ctrl+l"), hotkey("super+l"));
        assert_ne!(hotkey("ctrl+shift+a"), hotkey("ctrl+a"));
    }

    #[test]
    fn cmd_resolves_the_way_the_input_driver_maps_it() {
        assert_eq!(hotkey("cmd+q").resolve_cmd(false), hotkey("ctrl+q"));
        assert_eq!(hotkey("cmd+q").resolve_cmd(true), hotkey("super+q"));
        assert_eq!(hotkey("cmd+ctrl+q").resolve_cmd(false), hotkey("ctrl+q"));
        let expected = if cfg!(target_os = "macos") { "super+q" } else { "ctrl+q" };
        assert_eq!(hotkey("cmd+q").resolved(), hotkey(expected));
    }

    #[test]
    fn invalid_hotkeys_are_rejected() {
        for text in ["", "ctrl+", "ctrl++a", "ctrl+a+b", "ctrl+hyper", "ctrl+f13"] {
            assert!(
                matches!(Hotkey::parse(text), Err(PolicyError::InvalidHotkey { .. })),
                "{text:?} parsed as {:?}",
                Hotkey::parse(text)
            );
        }
        assert!(Hotkey::from_keys([]).is_err());
        assert!(serde_json::from_str::<Hotkey>(r#""ctrl+nope""#).is_err());
    }

    #[test]
    fn denied_hotkeys_match_the_chord_a_command_presses() {
        let gates = InputGateConfig {
            denied_hotkeys: BTreeSet::from([hotkey("ctrl+alt+delete"), hotkey("cmd+q")]),
            ..Default::default()
        };
        assert!(gates.denies(&Hotkey::from_keys(["CTRL", "Alt", "Del"]).unwrap()));
        assert!(!gates.denies(&Hotkey::from_keys(["ctrl", "delete"]).unwrap()));
        let quit = if cfg!(target_os = "macos") { ["super", "q"] } else { ["ctrl", "q"] };
        assert!(gates.denies(&Hotkey::from_keys(quit).unwrap()));
        assert!(gates.denies(&hotkey("command+q")));
    }

    #[test]
    fn denied_hotkeys_match_every_spelling_of_the_keys_the_driver_presses() {
        let plus = InputGateConfig { denied_hotkeys: BTreeSet::from([hotkey("ctrl+plus")]), ..Default::default() };
        assert!(plus.denies(&hotkey("ctrl+shift+=")));
        assert!(!plus.denies(&hotkey("ctrl+=")) && !plus.denies(&hotkey("ctrl+alt+shift+=")));
        let shifted =
            InputGateConfig { denied_hotkeys: BTreeSet::from([hotkey("ctrl+shift+=")]), ..Default::default() };
        assert!(shifted.denies(&hotkey("ctrl+plus")));
        let bang = InputGateConfig { denied_hotkeys: BTreeSet::from([hotkey("super+shift+1")]), ..Default::default() };
        assert!(bang.denies(&hotkey("super+!")));
        assert!(bang.denies_chord(&Chord::new([enigo::Key::Meta], enigo::Key::Unicode('!'))));
        assert!(bang.denies_chord(&Chord::new([enigo::Key::Meta, enigo::Key::LShift], enigo::Key::Unicode('1'))));
        assert!(
            !bang.denies_chord(&Chord::new([enigo::Key::Meta, enigo::Key::Unicode('a')], enigo::Key::Unicode('1')))
        );
        let alt = InputGateConfig { denied_hotkeys: BTreeSet::from([hotkey("ctrl+alt")]), ..Default::default() };
        assert!(alt.denies_chord(&Chord::new([enigo::Key::Control], enigo::Key::Alt)));
    }

    const ADR_PROFILE: &str = r#"{
      "app_policy_mode": "denylist",
      "presets": ["password_managers", "authenticators", "auth_prompts"],
      "app_rules": [
        { "id": "r1", "label": "Vault", "mode": "deny", "match": { "app_id": "org.example.Vault" } },
        { "id": "r2", "label": "Private window", "mode": "deny", "match": { "title_glob": "*Private Browsing*" } }
      ],
      "regions": [
        { "id": "z1", "label": "Chat", "kind": "exclude", "display": "DP-1", "rect": [0.75, 0.0, 0.25, 0.4], "enabled": true }
      ],
      "mask_style": "opaque_labeled",
      "shields": {
        "mask_self": true,
        "mask_notifications": false,
        "mask_password_fields": false,
        "redact_secret_patterns": false,
        "mask_unknown_windows": false,
        "blank_on_screen_lock": true,
        "mute_mic_on_curtain": true
      },
      "input_gates": {
        "confirm_on_app_switch": false,
        "confirm_on_password_field": false,
        "confirm_on_terminal_type": false,
        "denied_hotkeys": ["ctrl+alt+delete", "super+l"]
      }
    }"#;

    #[test]
    fn the_adr_profile_example_loads_and_serializes_back_unchanged() {
        let policy: PrivacyPolicy = serde_json::from_str(ADR_PROFILE).unwrap();
        assert_eq!(policy.app_rules.len(), 2);
        assert_eq!(policy.regions[0].display.as_deref(), Some("DP-1"));
        assert!(policy.shields.get(Shield::MaskSelf) && !policy.shields.get(Shield::MaskNotifications));
        assert!(policy.input_gates.denies(&hotkey("Win+L")));
        let expected: serde_json::Value = serde_json::from_str(ADR_PROFILE).unwrap();
        assert_eq!(serde_json::to_value(&policy).unwrap(), expected);
    }

    #[test]
    fn unknown_fields_and_names_fail_to_load() {
        let mut document: serde_json::Value = serde_json::from_str(ADR_PROFILE).unwrap();
        type Mutation = fn(&mut serde_json::Value);
        let cases: [(&str, Mutation); 7] = [
            ("policy field", |d| d["future_restriction"] = true.into()),
            ("shield", |d| d["shields"]["mask_everything"] = true.into()),
            ("input gate", |d| d["input_gates"]["confirm_on_paste"] = true.into()),
            ("rule field", |d| d["app_rules"][0]["scope"] = "session".into()),
            ("matcher", |d| d["app_rules"][0]["match"]["pid"] = 42.into()),
            ("region field", |d| d["regions"][0]["opacity"] = 0.5.into()),
            ("preset", |d| d["presets"][0] = "banking".into()),
        ];
        for (name, mutate) in cases {
            let mut changed = document.clone();
            mutate(&mut changed);
            assert!(serde_json::from_value::<PrivacyPolicy>(changed).is_err(), "unknown {name} was accepted");
        }
        document["app_policy_mode"] = "blocklist".into();
        assert!(serde_json::from_value::<PrivacyPolicy>(document).is_err());
    }

    #[test]
    fn invalid_rules_and_duplicate_ids_fail_to_load() {
        let duplicate = r#"{ "app_rules": [
            { "id": "r1", "label": "A", "mode": "deny", "match": { "app_id": "a" } },
            { "id": "r1", "label": "B", "mode": "deny", "match": { "app_id": "b" } } ] }"#;
        assert!(
            serde_json::from_str::<PrivacyPolicy>(duplicate).unwrap_err().to_string().contains("duplicate app rule")
        );
        let empty = r#"{ "app_rules": [ { "id": "r1", "label": "A", "mode": "deny", "match": {} } ] }"#;
        assert!(serde_json::from_str::<PrivacyPolicy>(empty).unwrap_err().to_string().contains("no matcher"));
        let blank =
            r#"{ "app_rules": [ { "id": "r1", "label": "A", "mode": "deny", "match": { "title_glob": " " } } ] }"#;
        assert!(serde_json::from_str::<PrivacyPolicy>(blank).is_err());
        let unnamed = r#"{ "app_rules": [ { "id": " ", "label": "A", "mode": "deny", "match": { "app_id": "a" } } ] }"#;
        assert!(serde_json::from_str::<PrivacyPolicy>(unnamed).is_err());
        let regions = r#"{ "regions": [
            { "id": "z", "label": "A", "kind": "exclude", "rect": [0, 0, 0.5, 0.5] },
            { "id": "z", "label": "B", "kind": "exclude", "rect": [0.5, 0.5, 0.5, 0.5] } ] }"#;
        assert!(serde_json::from_str::<PrivacyPolicy>(regions).is_err());
        assert_eq!(serde_json::from_str::<PrivacyPolicy>("{}").unwrap(), PrivacyPolicy::default());
    }

    #[test]
    fn loaded_presets_deny_their_curated_apps() {
        let all: PrivacyPolicy = serde_json::from_value(serde_json::json!({
            "presets": ["password_managers", "authenticators", "auth_prompts", "private_browsing", "chat_mail", "terminals"]
        }))
        .unwrap();
        assert_eq!(all.presets, BTreeSet::from(SensitiveAppPreset::ALL));
        let now = Instant::now();
        let cases = [
            (
                WindowIdentity { app_id: Some("org.keepassxc.KeePassXC"), ..Default::default() },
                SensitiveAppPreset::PasswordManagers,
            ),
            (
                WindowIdentity { bundle_id: Some("com.1password.1password"), ..Default::default() },
                SensitiveAppPreset::PasswordManagers,
            ),
            (
                WindowIdentity { app_id: Some("com.belmoussaoui.Authenticator"), ..Default::default() },
                SensitiveAppPreset::Authenticators,
            ),
            (
                WindowIdentity { executable: Some("/usr/bin/pinentry-gnome3"), ..Default::default() },
                SensitiveAppPreset::AuthPrompts,
            ),
            (
                WindowIdentity {
                    executable: Some(r"C:\Windows\System32\CredentialUIBroker.exe"),
                    ..Default::default()
                },
                SensitiveAppPreset::AuthPrompts,
            ),
            (
                WindowIdentity { title: Some("Docs - Google Chrome (Incognito)"), ..Default::default() },
                SensitiveAppPreset::PrivateBrowsing,
            ),
            (WindowIdentity { wm_class: Some("Signal"), ..Default::default() }, SensitiveAppPreset::ChatMail),
            (WindowIdentity { bundle_id: Some("com.apple.mail"), ..Default::default() }, SensitiveAppPreset::ChatMail),
            (WindowIdentity { app_id: Some("org.gnome.Ptyxis"), ..Default::default() }, SensitiveAppPreset::Terminals),
        ];
        for (identity, preset) in cases {
            assert_eq!(
                all.app_decision(&identity, now),
                AppDecision::Denied(DenyMatch::Preset(preset)),
                "{identity:?}"
            );
            let alone = PrivacyPolicy { presets: BTreeSet::from([preset]), ..Default::default() };
            assert!(alone.app_decision(&identity, now).is_protected());
        }
        let calculator =
            WindowIdentity { app_id: Some("org.gnome.Calculator"), title: Some("Calculator"), ..Default::default() };
        assert_eq!(all.app_decision(&calculator, now), AppDecision::Allowed);
        let empty = PrivacyPolicy::default();
        assert_eq!(
            empty.app_decision(&WindowIdentity { app_id: Some("org.keepassxc.KeePassXC"), ..Default::default() }, now),
            AppDecision::Allowed
        );
    }

    #[test]
    fn profile_templates_are_valid_and_round_trip() {
        for profile in PrivacyProfile::BUILT_INS {
            let template = profile.template().unwrap();
            template.validate_profile_layer().unwrap();
            let json = serde_json::to_string(&template).unwrap();
            assert_eq!(serde_json::from_str::<PrivacyPolicy>(&json).unwrap(), template, "{profile}");
            let name = serde_json::to_value(&profile).unwrap();
            assert_eq!(name, serde_json::Value::from(profile.name()));
            assert_eq!(serde_json::from_value::<PrivacyProfile>(name).unwrap(), profile);
        }
        assert_eq!(PrivacyProfile::Default.template().unwrap(), PrivacyPolicy::default());
        let strict = PrivacyProfile::Strict.template().unwrap();
        assert_eq!(strict.mask_style, MaskStyle::SolidBlack);
        assert!(Shield::ALL.iter().all(|&shield| strict.shields.get(shield)));
        assert!(InputGate::ALL.iter().all(|&gate| strict.input_gates.get(gate)));
        let single = PrivacyProfile::SingleApp.template().unwrap();
        assert_eq!(
            single.app_decision(&window("org.gnome.Calculator", ""), Instant::now()),
            AppDecision::NotAllowlisted
        );
        let coding = PrivacyProfile::Coding.template().unwrap();
        assert!(coding.app_decision(&window("org.example.Editor", "app/.env - Editor"), Instant::now()).is_protected());
    }

    #[test]
    fn edits_that_can_hide_pixels_raise_the_protect_epoch_after_publishing() {
        let handle = handle(PrivacyPolicy::default());
        let session = RuleScope::Session;
        let chat = region("chat", RegionKind::Spotlight, None, [0.5, 0.5, 0.25, 0.25], session);
        let password_managers = SensitiveAppPreset::PasswordManagers;
        let steps = [
            (PolicyEdit::AddRegion(chat), 1),
            (PolicyEdit::SetCurtain(true), 2),
            (PolicyEdit::SetCurtain(false), 2),
            (PolicyEdit::SetShield(Shield::MaskSelf, true), 3),
            (PolicyEdit::SetShield(Shield::MaskSelf, false), 3),
            (PolicyEdit::SetMaskStyle(MaskStyle::SolidBlack), 3),
            (PolicyEdit::SetInputGate(InputGate::ConfirmOnAppSwitch, true), 3),
            (PolicyEdit::AddDeniedHotkey(hotkey("super+l")), 3),
            (PolicyEdit::AddPreset(password_managers), 4),
            (PolicyEdit::AddPreset(password_managers), 4),
            (PolicyEdit::RemovePreset(password_managers), 4),
            (PolicyEdit::SetAppPolicyMode(AppPolicyMode::Allowlist), 5),
            (PolicyEdit::SetAppPolicyMode(AppPolicyMode::Denylist), 5),
            (PolicyEdit::RemoveRegion("chat".into()), 6),
            (PolicyEdit::RemoveRegion("chat".into()), 6),
        ];
        for (edit, epoch) in steps {
            let _ = handle.update(edit.clone(), PolicyOrigin::Session);
            assert_eq!(handle.health().protect_epoch(), epoch, "after {edit:?}");
        }
    }

    #[test]
    fn an_edit_commits_above_any_epoch_the_masker_raised_from_older_state() {
        let handle = handle(PrivacyPolicy::default());
        let health = handle.health();
        let stale = handle.load();
        assert_eq!(health.raise_protect_epoch_from(0).unwrap(), Some(1));
        handle.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
        assert_eq!(health.protect_epoch(), 2, "the masker's stamp of 1 is dropped once the edit commits");
        assert!(!stale.masks_pixels() && handle.load().masks_pixels());
        assert_eq!(health.raise_protect_epoch_from(1).unwrap(), None, "a masker that read 1 loads the state again");
    }

    #[test]
    fn accepted_edits_increase_the_revision_and_no_ops_do_not() {
        let handle = handle(PrivacyPolicy::default());
        let session = RuleScope::Session;
        assert_eq!(handle.load().revision(), 0);
        let chat = region("chat", RegionKind::Exclude, None, [0.5, 0.5, 0.25, 0.25], session);
        assert_eq!(handle.update(PolicyEdit::AddRegion(chat.clone()), PolicyOrigin::Session), Ok(1));
        let expanded = RegionMask { rect: NormalizedRect::new(0.4, 0.4, 0.5, 0.5).unwrap(), ..chat.clone() };
        assert_eq!(handle.update(PolicyEdit::UpdateRegion(expanded.clone()), PolicyOrigin::Session), Ok(2));
        assert_eq!(handle.load().policy().regions, vec![expanded]);
        assert_eq!(handle.update(PolicyEdit::UpdateRegion(chat.clone()), PolicyOrigin::Session), Ok(3));
        assert_eq!(handle.load().policy().regions, vec![chat.clone()]);
        let before = handle.load();
        assert_eq!(handle.update(PolicyEdit::UpdateRegion(chat), PolicyOrigin::Session), Ok(3));
        assert_eq!(handle.update(PolicyEdit::SetShield(Shield::MaskSelf, false), PolicyOrigin::Profile), Ok(3));
        assert!(Arc::ptr_eq(&before, &handle.load()));
        assert_eq!(handle.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Mcp), Ok(4));
        assert!(handle.load().curtain_active());
        assert_eq!(handle.update(PolicyEdit::RemoveRegion("chat".into()), PolicyOrigin::Session), Ok(5));
        assert!(handle.load().policy().regions.is_empty());
    }

    fn cli_locked_handle() -> PrivacyPolicyHandle {
        let profile = PrivacyPolicy {
            regions: vec![region("saved", RegionKind::Exclude, None, [0.0, 0.0, 0.2, 0.2], RuleScope::Persistent)],
            ..Default::default()
        };
        let handle = handle(profile);
        let session = RuleScope::Session;
        let edits = [
            PolicyEdit::SetShield(Shield::MaskNotifications, true),
            PolicyEdit::SetInputGate(InputGate::ConfirmOnAppSwitch, true),
            PolicyEdit::AddPreset(SensitiveAppPreset::PasswordManagers),
            PolicyEdit::AddDeniedHotkey(hotkey("super+l")),
            PolicyEdit::AddAppRule(rule(
                "cli-vault",
                RuleMode::Deny,
                matcher(MatchField::AppId, "org.example.Vault"),
                session,
            )),
            PolicyEdit::AddRegion(region(
                "cli-chat",
                RegionKind::Exclude,
                Some("DP-1"),
                [0.75, 0.0, 0.25, 0.4],
                session,
            )),
            PolicyEdit::SetMaskStyle(MaskStyle::SolidBlack),
            PolicyEdit::SetAppPolicyMode(AppPolicyMode::Allowlist),
            PolicyEdit::SetCurtain(true),
        ];
        for edit in edits {
            handle.update(edit, PolicyOrigin::Cli).unwrap();
        }
        handle
    }

    #[test]
    fn cli_locks_refuse_weakening_edits_and_leave_the_state_unchanged() {
        let handle = cli_locked_handle();
        let before = handle.load();
        let shrunk = RegionMask {
            rect: NormalizedRect::new(0.8, 0.0, 0.2, 0.2).unwrap(),
            ..before.policy().regions.iter().find(|r| r.id == "cli-chat").unwrap().clone()
        };
        let refusals = [
            (PolicyEdit::SetShield(Shield::MaskNotifications, false), PolicyLock::Shield(Shield::MaskNotifications)),
            (
                PolicyEdit::SetInputGate(InputGate::ConfirmOnAppSwitch, false),
                PolicyLock::InputGate(InputGate::ConfirmOnAppSwitch),
            ),
            (
                PolicyEdit::RemovePreset(SensitiveAppPreset::PasswordManagers),
                PolicyLock::Preset(SensitiveAppPreset::PasswordManagers),
            ),
            (PolicyEdit::RemoveDeniedHotkey(hotkey("win+L")), PolicyLock::DeniedHotkey(hotkey("super+l"))),
            (PolicyEdit::RemoveAppRule("cli-vault".into()), PolicyLock::AppRule("cli-vault".into())),
            (PolicyEdit::RemoveRegion("cli-chat".into()), PolicyLock::Region("cli-chat".into())),
            (
                PolicyEdit::UpdateRegion(RegionMask { scope: RuleScope::Session, ..shrunk.clone() }),
                PolicyLock::Region("cli-chat".into()),
            ),
            (
                PolicyEdit::UpdateRegion(RegionMask { enabled: false, scope: RuleScope::Session, ..shrunk }),
                PolicyLock::Region("cli-chat".into()),
            ),
            (PolicyEdit::SetMaskStyle(MaskStyle::OpaqueLabeled), PolicyLock::MaskStyle),
            (PolicyEdit::SetAppPolicyMode(AppPolicyMode::Denylist), PolicyLock::AppPolicyMode),
            (PolicyEdit::SetCurtain(false), PolicyLock::Curtain),
        ];
        for (edit, lock) in refusals {
            for origin in [PolicyOrigin::Profile, PolicyOrigin::Session] {
                let edit = match (&edit, origin) {
                    (PolicyEdit::UpdateRegion(region), PolicyOrigin::Profile) => {
                        PolicyEdit::UpdateRegion(RegionMask { scope: RuleScope::Persistent, ..region.clone() })
                    }
                    _ => edit.clone(),
                };
                assert_eq!(
                    handle.update(edit.clone(), origin),
                    Err(PolicyRefusal::Locked(lock.clone())),
                    "{edit:?} from {origin}"
                );
                assert!(Arc::ptr_eq(&before, &handle.load()), "{edit:?} from {origin} changed the state");
            }
        }
        assert_eq!(before.locks().len(), 9);
        assert!(before.curtain_active());
        assert!(before.is_locked(&PolicyLock::Region("cli-chat".into())));
        assert!(!before.is_locked(&PolicyLock::Region("saved".into())));
    }

    #[test]
    fn cli_locks_still_allow_further_restrictions_and_unlocked_weakening() {
        let handle = cli_locked_handle();
        let revision = handle.load().revision();
        assert_eq!(
            handle.update(PolicyEdit::SetShield(Shield::MaskNotifications, true), PolicyOrigin::Session),
            Ok(revision + 1)
        );
        assert_eq!(handle.update(PolicyEdit::SetShield(Shield::MaskSelf, true), PolicyOrigin::Mcp), Ok(revision + 2));
        assert_eq!(handle.update(PolicyEdit::RemoveRegion("saved".into()), PolicyOrigin::Session), Ok(revision + 3));
        let state = handle.load();
        assert!(state.policy().shields.mask_notifications && state.policy().shields.mask_self);
        assert!(!state.policy().regions.iter().any(|r| r.id == "saved"));
        assert!(state.persistent_policy().regions.iter().any(|r| r.id == "saved"));
    }

    #[test]
    fn a_cli_allowlist_refuses_allow_rules_from_every_other_layer() {
        let handle = cli_locked_handle();
        let before = handle.load();
        let terminal = matcher(MatchField::AppId, "org.gnome.Terminal");
        let cases = [
            (PolicyOrigin::Profile, RuleScope::Persistent),
            (PolicyOrigin::Session, RuleScope::Session),
            (PolicyOrigin::Session, RuleScope::TemporaryUntil(Instant::now() + Duration::from_secs(30))),
        ];
        for (origin, scope) in cases {
            let edit = PolicyEdit::AddAppRule(rule("allow-terminal", RuleMode::Allow, terminal.clone(), scope));
            assert_eq!(handle.update(edit, origin), Err(PolicyRefusal::Locked(PolicyLock::AppPolicyMode)));
        }
        let mut profile = PrivacyProfile::SingleApp.template().unwrap();
        profile.app_rules.push(rule("allow-terminal", RuleMode::Allow, terminal, RuleScope::Persistent));
        let edit = PolicyEdit::SwitchProfile(PrivacyProfile::SingleApp, Box::new(profile));
        assert_eq!(handle.update(edit, PolicyOrigin::Session), Err(PolicyRefusal::Locked(PolicyLock::AppPolicyMode)));
        assert!(Arc::ptr_eq(&before, &handle.load()));
    }

    #[test]
    fn a_cli_spotlight_refuses_wider_spotlights_on_its_display() {
        let handle = handle(PrivacyPolicy::default());
        let session = RuleScope::Session;
        let cli = region("cli-lens", RegionKind::Spotlight, Some("DP-1"), [0.25, 0.25, 0.5, 0.5], session);
        handle.update(PolicyEdit::AddRegion(cli), PolicyOrigin::Cli).unwrap();
        let before = handle.load();
        for display in [Some("DP-1"), None] {
            let wider = region("wider", RegionKind::Spotlight, display, [0.0, 0.0, 1.0, 1.0], session);
            let refused = handle.update(PolicyEdit::AddRegion(wider), PolicyOrigin::Session);
            assert_eq!(refused, Err(PolicyRefusal::Locked(PolicyLock::Region("cli-lens".into()))));
            assert!(Arc::ptr_eq(&before, &handle.load()));
        }
        let elsewhere = region("elsewhere", RegionKind::Spotlight, Some("HDMI-1"), [0.0, 0.0, 1.0, 1.0], session);
        assert!(handle.update(PolicyEdit::AddRegion(elsewhere), PolicyOrigin::Session).is_ok());
        let second = region("second", RegionKind::Spotlight, Some("HDMI-1"), [0.0, 0.0, 0.5, 0.5], session);
        assert_eq!(
            handle.update(PolicyEdit::AddRegion(second), PolicyOrigin::Cli),
            Err(PolicyRefusal::RestrictOnly(PolicyOrigin::Cli))
        );
    }

    #[test]
    fn restrict_only_origins_cannot_weaken_or_persist() {
        let profile = PrivacyPolicy {
            app_rules: vec![rule(
                "saved",
                RuleMode::Deny,
                matcher(MatchField::AppId, "org.example.Vault"),
                RuleScope::Persistent,
            )],
            shields: AutoShieldConfig { mask_self: true, ..Default::default() },
            ..Default::default()
        };
        let handle = handle(profile);
        let before = handle.load();
        let session = RuleScope::Session;
        let allow = rule("allow", RuleMode::Allow, matcher(MatchField::AppId, "org.gnome.Terminal"), session);
        let deny = rule("deny", RuleMode::Deny, matcher(MatchField::AppId, "org.example.Chat"), session);
        let refusals = [
            (PolicyOrigin::Mcp, PolicyEdit::RemoveAppRule("saved".into())),
            (PolicyOrigin::Mcp, PolicyEdit::SetShield(Shield::MaskSelf, false)),
            (PolicyOrigin::Mcp, PolicyEdit::SetCurtain(false)),
            (PolicyOrigin::Mcp, PolicyEdit::ExpireTemporary(Instant::now() + Duration::from_secs(3_600))),
            (PolicyOrigin::Cli, PolicyEdit::ExpireTemporary(Instant::now())),
            (PolicyOrigin::Mcp, PolicyEdit::AddAppRule(allow.clone())),
            (PolicyOrigin::Mcp, PolicyEdit::AddAppRule(AppRule { scope: RuleScope::Persistent, ..deny.clone() })),
            (PolicyOrigin::Mcp, PolicyEdit::SetAppPolicyMode(AppPolicyMode::Denylist)),
            (
                PolicyOrigin::Mcp,
                PolicyEdit::SwitchProfile(PrivacyProfile::Strict, Box::new(PrivacyProfile::Strict.template().unwrap())),
            ),
            (PolicyOrigin::Cli, PolicyEdit::RemovePreset(SensitiveAppPreset::Terminals)),
            (PolicyOrigin::Cli, PolicyEdit::SetMaskStyle(MaskStyle::OpaqueLabeled)),
            (
                PolicyOrigin::Cli,
                PolicyEdit::AddRegion(RegionMask {
                    enabled: false,
                    ..region("off", RegionKind::Exclude, None, [0.0, 0.0, 0.1, 0.1], session)
                }),
            ),
        ];
        for (origin, edit) in refusals {
            assert_eq!(handle.update(edit.clone(), origin), Err(PolicyRefusal::RestrictOnly(origin)), "{edit:?}");
            assert!(Arc::ptr_eq(&before, &handle.load()));
        }
        assert_eq!(handle.update(PolicyEdit::AddAppRule(deny), PolicyOrigin::Mcp), Ok(1));
        assert_eq!(handle.update(PolicyEdit::AddAppRule(allow), PolicyOrigin::Cli), Ok(2));
        handle.update(PolicyEdit::SetAppPolicyMode(AppPolicyMode::Allowlist), PolicyOrigin::Cli).unwrap();
        let late = rule("late", RuleMode::Allow, matcher(MatchField::AppId, "org.example.Editor"), session);
        assert_eq!(
            handle.update(PolicyEdit::AddAppRule(late), PolicyOrigin::Cli),
            Err(PolicyRefusal::RestrictOnly(PolicyOrigin::Cli))
        );
        assert_eq!(handle.update(PolicyEdit::RemoveAppRule("deny".into()), PolicyOrigin::Session), Ok(4));
        assert!(handle.load().persistent_policy().app_rules.iter().all(|r| r.id == "saved"));
    }

    #[test]
    fn a_cli_allow_rule_cannot_accept_windows_a_saved_unknown_window_shield_hides() {
        let shield = AutoShieldConfig { mask_unknown_windows: true, ..Default::default() };
        let handle = handle(PrivacyPolicy { shields: shield, ..Default::default() });
        let allow =
            rule("allow", RuleMode::Allow, matcher(MatchField::AppId, "org.example.Editor"), RuleScope::Session);
        assert_eq!(
            handle.update(PolicyEdit::AddAppRule(allow), PolicyOrigin::Cli),
            Err(PolicyRefusal::RestrictOnly(PolicyOrigin::Cli))
        );
    }

    #[test]
    fn scopes_must_match_the_layer_an_edit_lands_in() {
        let handle = handle(PrivacyPolicy::default());
        let deny = |scope| PolicyEdit::AddAppRule(rule("r", RuleMode::Deny, matcher(MatchField::AppId, "a"), scope));
        let mismatch = |origin| Err(PolicyRefusal::Invalid(PolicyError::ScopeMismatch { origin }));
        assert_eq!(handle.update(deny(RuleScope::Session), PolicyOrigin::Profile), mismatch(PolicyOrigin::Profile));
        assert_eq!(handle.update(deny(RuleScope::Persistent), PolicyOrigin::Session), mismatch(PolicyOrigin::Session));
        let mut profile = PrivacyPolicy::default();
        profile.app_rules.push(rule("r", RuleMode::Deny, matcher(MatchField::AppId, "a"), RuleScope::Session));
        assert_eq!(
            PrivacyPolicyHandle::new(PrivacyProfile::Default, profile).unwrap_err(),
            PolicyError::ScopeMismatch { origin: PolicyOrigin::Profile }
        );
        assert_eq!(handle.load().revision(), 0);
    }

    #[test]
    fn session_overrides_never_reach_the_persistent_profile() {
        let profile = PrivacyPolicy {
            presets: BTreeSet::from([SensitiveAppPreset::ChatMail]),
            app_rules: vec![rule(
                "saved",
                RuleMode::Deny,
                matcher(MatchField::AppId, "org.example.Vault"),
                RuleScope::Persistent,
            )],
            regions: vec![region("corner", RegionKind::Exclude, None, [0.0, 0.0, 0.2, 0.2], RuleScope::Persistent)],
            shields: AutoShieldConfig { mask_notifications: true, ..Default::default() },
            ..Default::default()
        };
        let handle = handle(profile.clone());
        let moved = region("corner", RegionKind::Exclude, None, [0.8, 0.8, 0.2, 0.2], RuleScope::Session);
        let edits = [
            PolicyEdit::SetShield(Shield::MaskNotifications, false),
            PolicyEdit::RemovePreset(SensitiveAppPreset::ChatMail),
            PolicyEdit::RemoveAppRule("saved".into()),
            PolicyEdit::UpdateRegion(moved.clone()),
            PolicyEdit::AddDeniedHotkey(hotkey("super+l")),
        ];
        for edit in edits {
            handle.update(edit, PolicyOrigin::Session).unwrap();
        }
        let state = handle.load();
        assert_eq!(state.persistent_policy(), &profile);
        let effective = state.policy();
        assert!(
            !effective.shields.mask_notifications && effective.presets.is_empty() && effective.app_rules.is_empty()
        );
        assert_eq!(effective.regions, vec![moved]);
        assert!(effective.input_gates.denies(&hotkey("super+l")));
        assert!(state.locks().is_empty());
    }

    #[test]
    fn profile_edits_replace_the_matching_session_override() {
        let profile = PrivacyPolicy {
            regions: vec![region("corner", RegionKind::Exclude, None, [0.0, 0.0, 0.2, 0.2], RuleScope::Persistent)],
            ..Default::default()
        };
        let handle = handle(profile);
        handle.update(PolicyEdit::SetShield(Shield::MaskSelf, false), PolicyOrigin::Session).unwrap();
        handle.update(PolicyEdit::SetShield(Shield::MaskSelf, true), PolicyOrigin::Profile).unwrap();
        let moved = region("corner", RegionKind::Exclude, None, [0.8, 0.8, 0.2, 0.2], RuleScope::Session);
        handle.update(PolicyEdit::UpdateRegion(moved), PolicyOrigin::Session).unwrap();
        let grown = region("corner", RegionKind::Exclude, None, [0.0, 0.0, 0.4, 0.4], RuleScope::Persistent);
        handle.update(PolicyEdit::UpdateRegion(grown.clone()), PolicyOrigin::Profile).unwrap();
        let state = handle.load();
        assert!(state.policy().shields.mask_self && state.persistent_policy().shields.mask_self);
        assert_eq!(state.policy().regions, vec![grown.clone()]);
        assert_eq!(state.persistent_policy().regions, vec![grown]);
        let moved = region("corner", RegionKind::Exclude, None, [0.8, 0.8, 0.2, 0.2], RuleScope::Session);
        handle.update(PolicyEdit::UpdateRegion(moved), PolicyOrigin::Session).unwrap();
        handle.update(PolicyEdit::RemoveRegion("corner".into()), PolicyOrigin::Profile).unwrap();
        assert!(handle.load().policy().regions.is_empty());
        let vault = matcher(MatchField::AppId, "org.example.Vault");
        handle
            .update(
                PolicyEdit::AddAppRule(rule("r", RuleMode::Deny, vault.clone(), RuleScope::Persistent)),
                PolicyOrigin::Profile,
            )
            .unwrap();
        handle.update(PolicyEdit::RemoveAppRule("r".into()), PolicyOrigin::Session).unwrap();
        handle
            .update(PolicyEdit::AddAppRule(rule("r", RuleMode::Deny, vault, RuleScope::Session)), PolicyOrigin::Session)
            .unwrap();
        handle.update(PolicyEdit::RemoveAppRule("r".into()), PolicyOrigin::Profile).unwrap();
        assert!(handle.load().policy().app_rules.is_empty());
    }

    #[test]
    fn a_profile_chosen_on_the_command_line_is_locked() {
        let handle = handle(PrivacyPolicy::default());
        let strict =
            PolicyEdit::SwitchProfile(PrivacyProfile::Strict, Box::new(PrivacyProfile::Strict.template().unwrap()));
        assert_eq!(handle.update(strict, PolicyOrigin::Cli), Ok(1));
        let state = handle.load();
        assert_eq!(state.active_profile(), PrivacyProfile::Strict);
        assert_eq!(state.persistent_policy(), &PrivacyProfile::Strict.template().unwrap());
        let back = PolicyEdit::SwitchProfile(PrivacyProfile::Default, Box::default());
        assert_eq!(handle.update(back.clone(), PolicyOrigin::Session), Err(PolicyRefusal::Locked(PolicyLock::Profile)));
        assert_eq!(handle.update(back, PolicyOrigin::Profile), Err(PolicyRefusal::Locked(PolicyLock::Profile)));
        assert_eq!(
            handle.update(PolicyEdit::SetShield(Shield::MaskNotifications, false), PolicyOrigin::Profile),
            Ok(2)
        );
    }

    #[test]
    fn a_user_profile_switch_keeps_session_and_cli_layers() {
        let handle = handle(PrivacyPolicy::default());
        handle.update(PolicyEdit::SetShield(Shield::MaskSelf, true), PolicyOrigin::Cli).unwrap();
        handle.update(PolicyEdit::SetShield(Shield::RedactSecretPatterns, false), PolicyOrigin::Session).unwrap();
        let coding =
            PolicyEdit::SwitchProfile(PrivacyProfile::Coding, Box::new(PrivacyProfile::Coding.template().unwrap()));
        assert_eq!(handle.update(coding, PolicyOrigin::Session), Ok(3));
        let state = handle.load();
        assert_eq!(state.active_profile(), PrivacyProfile::Coding);
        assert!(state.policy().shields.mask_self && !state.policy().shields.redact_secret_patterns);
        assert!(state.persistent_policy().shields.redact_secret_patterns);
    }

    #[test]
    fn a_profile_switch_drops_session_overrides_of_the_old_profiles_entries() {
        let persistent = RuleScope::Persistent;
        let first = PrivacyPolicy {
            app_rules: vec![rule(
                "secret",
                RuleMode::Deny,
                matcher(MatchField::AppId, "org.example.Vault"),
                persistent,
            )],
            regions: vec![
                region("z1", RegionKind::Exclude, None, [0.0, 0.0, 0.2, 0.2], persistent),
                region("z2", RegionKind::Exclude, None, [0.0, 0.8, 0.2, 0.2], persistent),
            ],
            ..Default::default()
        };
        let second = PrivacyPolicy {
            app_rules: vec![rule("secret", RuleMode::Deny, matcher(MatchField::AppId, "org.example.Chat"), persistent)],
            regions: vec![
                region("z1", RegionKind::Exclude, None, [0.5, 0.5, 0.5, 0.5], persistent),
                region("z2", RegionKind::Exclude, None, [0.8, 0.0, 0.2, 0.2], persistent),
            ],
            ..Default::default()
        };
        let handle = handle(first);
        let session = RuleScope::Session;
        let own = region("own", RegionKind::Exclude, None, [0.4, 0.4, 0.1, 0.1], session);
        let edits = [
            PolicyEdit::RemoveAppRule("secret".into()),
            PolicyEdit::RemoveRegion("z1".into()),
            PolicyEdit::UpdateRegion(region("z2", RegionKind::Exclude, None, [0.0, 0.9, 0.1, 0.1], session)),
            PolicyEdit::AddRegion(own.clone()),
            PolicyEdit::SetShield(Shield::MaskSelf, true),
        ];
        for edit in edits {
            handle.update(edit, PolicyOrigin::Session).unwrap();
        }
        let switch = PolicyEdit::SwitchProfile(PrivacyProfile::Coding, Box::new(second.clone()));
        handle.update(switch, PolicyOrigin::Session).unwrap();
        let state = handle.load();
        assert_eq!(state.policy().app_rules, second.app_rules);
        assert_eq!(state.policy().regions, [second.regions.clone(), vec![own]].concat());
        assert!(state.policy().shields.mask_self);
        assert_eq!(state.persistent_policy(), &second);
    }

    #[test]
    fn a_cli_profile_switch_cannot_widen_cli_restrictions() {
        let handle = handle(PrivacyPolicy::default());
        let lens = region("cli-lens", RegionKind::Spotlight, Some("DP-1"), [0.25, 0.25, 0.5, 0.5], RuleScope::Session);
        handle.update(PolicyEdit::AddRegion(lens), PolicyOrigin::Cli).unwrap();
        handle.update(PolicyEdit::SetAppPolicyMode(AppPolicyMode::Allowlist), PolicyOrigin::Cli).unwrap();
        let before = handle.load();
        let persistent = RuleScope::Persistent;
        let terminal = matcher(MatchField::AppId, "org.gnome.Terminal");
        let wide = PrivacyPolicy {
            regions: vec![region("wide", RegionKind::Spotlight, Some("DP-1"), [0.0, 0.0, 1.0, 1.0], persistent)],
            ..Default::default()
        };
        let allowing = PrivacyPolicy {
            app_rules: vec![rule("allow-terminal", RuleMode::Allow, terminal, persistent)],
            ..Default::default()
        };
        for (policy, lock) in [(wide, PolicyLock::Region("cli-lens".into())), (allowing, PolicyLock::AppPolicyMode)] {
            let switch = PolicyEdit::SwitchProfile(PrivacyProfile::Coding, Box::new(policy));
            assert_eq!(handle.update(switch, PolicyOrigin::Cli), Err(PolicyRefusal::Locked(lock)));
            assert!(Arc::ptr_eq(&before, &handle.load()));
        }
        let strict =
            PolicyEdit::SwitchProfile(PrivacyProfile::Strict, Box::new(PrivacyProfile::Strict.template().unwrap()));
        assert_eq!(handle.update(strict, PolicyOrigin::Cli), Ok(before.revision() + 1));
        assert!(handle.load().is_locked(&PolicyLock::Profile));
    }

    #[test]
    fn expiring_temporary_entries_drops_only_expired_ones() {
        let handle = handle(PrivacyPolicy::default());
        let start = Instant::now();
        let soon = RuleScope::TemporaryUntil(start + Duration::from_secs(10));
        let later = RuleScope::TemporaryUntil(start + Duration::from_secs(60));
        let edits = [
            PolicyEdit::AddAppRule(rule("soon", RuleMode::Deny, matcher(MatchField::AppId, "a"), soon)),
            PolicyEdit::AddAppRule(rule("later", RuleMode::Deny, matcher(MatchField::AppId, "b"), later)),
            PolicyEdit::AddRegion(region("brief", RegionKind::Exclude, None, [0.0, 0.0, 0.5, 0.5], soon)),
        ];
        for edit in edits {
            handle.update(edit, PolicyOrigin::Session).unwrap();
        }
        assert_eq!(handle.update(PolicyEdit::ExpireTemporary(start), PolicyOrigin::Session), Ok(3));
        assert_eq!(
            handle.update(PolicyEdit::ExpireTemporary(start + Duration::from_secs(10)), PolicyOrigin::Session),
            Ok(4)
        );
        let state = handle.load();
        assert_eq!(state.policy().app_rules.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["later"]);
        assert!(state.policy().regions.is_empty());
    }

    #[test]
    fn a_saved_region_cannot_be_overridden_until_a_deadline() {
        let saved = region("corner", RegionKind::Exclude, None, [0.0, 0.0, 0.2, 0.2], RuleScope::Persistent);
        let handle = handle(PrivacyPolicy { regions: vec![saved.clone()], ..Default::default() });
        let deadline = RuleScope::TemporaryUntil(Instant::now() + Duration::from_secs(30));
        let brief = region("corner", RegionKind::Exclude, None, [0.0, 0.0, 0.1, 0.1], deadline);
        let refused = handle.update(PolicyEdit::UpdateRegion(brief.clone()), PolicyOrigin::Session);
        assert_eq!(refused, Err(PolicyRefusal::Invalid(PolicyError::TemporaryOverride("corner".into()))));
        let moved = RegionMask { scope: RuleScope::Session, ..brief.clone() };
        handle.update(PolicyEdit::UpdateRegion(moved), PolicyOrigin::Session).unwrap();
        let refused = handle.update(PolicyEdit::UpdateRegion(brief), PolicyOrigin::Session);
        assert_eq!(refused, Err(PolicyRefusal::Invalid(PolicyError::TemporaryOverride("corner".into()))));
        let own = region("own", RegionKind::Exclude, None, [0.5, 0.5, 0.2, 0.2], RuleScope::Session);
        handle.update(PolicyEdit::AddRegion(own.clone()), PolicyOrigin::Session).unwrap();
        let own_brief = RegionMask { scope: deadline, ..own };
        assert!(handle.update(PolicyEdit::UpdateRegion(own_brief), PolicyOrigin::Session).is_ok());
        assert_eq!(handle.load().persistent_policy().regions, vec![saved]);
    }

    #[test]
    fn edits_to_unknown_or_duplicate_ids_are_refused() {
        let handle = handle(PrivacyPolicy::default());
        let session = RuleScope::Session;
        let deny = rule("r", RuleMode::Deny, matcher(MatchField::AppId, "a"), session);
        handle.update(PolicyEdit::AddAppRule(deny.clone()), PolicyOrigin::Session).unwrap();
        let duplicate = handle.update(PolicyEdit::AddAppRule(deny), PolicyOrigin::Mcp);
        assert_eq!(duplicate, Err(PolicyRefusal::Invalid(PolicyError::DuplicateAppRule("r".into()))));
        let unknown = handle.update(PolicyEdit::RemoveRegion("missing".into()), PolicyOrigin::Session);
        assert_eq!(unknown, Err(PolicyRefusal::Invalid(PolicyError::UnknownRegion("missing".into()))));
        let nan = PolicyEdit::AddAppRule(rule("", RuleMode::Deny, matcher(MatchField::AppId, "a"), session));
        assert_eq!(handle.update(nan, PolicyOrigin::Session), Err(PolicyRefusal::Invalid(PolicyError::EmptyId)));
        assert_eq!(handle.load().revision(), 1);
    }

    #[test]
    fn concurrent_writers_never_lose_an_edit_and_readers_see_whole_states() {
        let handle = handle(PrivacyPolicy::default());
        let writers = 4;
        let edits_each = 50;
        std::thread::scope(|scope| {
            for writer in 0..writers {
                let handle = handle.clone();
                scope.spawn(move || {
                    for edit in 0..edits_each {
                        let id = format!("w{writer}-{edit}");
                        let deny = rule(&id, RuleMode::Deny, matcher(MatchField::AppId, &id), RuleScope::Session);
                        handle.update(PolicyEdit::AddAppRule(deny), PolicyOrigin::Session).unwrap();
                    }
                });
            }
            let reader = handle.clone();
            scope.spawn(move || {
                let mut last = 0;
                for _ in 0..1_000 {
                    let state = reader.load();
                    assert!(state.revision() >= last);
                    assert_eq!(state.policy().app_rules.len() as u64, state.revision());
                    last = state.revision();
                }
            });
        });
        let state = handle.load();
        assert_eq!(state.revision(), (writers * edits_each) as u64);
        assert_eq!(state.policy().app_rules.len(), writers * edits_each);
    }
}
