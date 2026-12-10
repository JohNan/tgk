//! Keyboard, pointer, wheel, text, and focus input events.
//!
//! Terminals report raw key and mouse events using these types, and the engine routes them to
//! interactive content as [`InputEvent`] values with pointer coordinates mapped into the
//! content's viewport.

use std::fmt;
use std::ops::{BitOr, BitOrAssign};

use crate::geometry::PixelPoint;

/// Input event delivered to a renderer's content.
///
/// Pointer and wheel positions are in device pixels relative to the content viewport.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum InputEvent {
    /// Content gained (`true`) or lost (`false`) keyboard focus.
    Focus(bool),
    /// Text inserted directly (for example, via bracketed paste).
    Text(String),
    /// Keyboard press, repeat, or release event.
    ///
    /// Every press delivered to content is paired with a matching release, even in terminals
    /// that do not report key releases.
    Key(KeyEvent),
    /// Mouse button press/release, cursor movement, or cursor leave event.
    Pointer(PointerEvent),
    /// Mouse wheel or trackpad scroll event.
    Wheel(WheelEvent),
}

/// Mouse or pointer event over a renderer's content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PointerEvent {
    /// Kind of pointer action.
    pub kind: PointerKind,
    /// Cursor position in device pixels relative to the viewport.
    ///
    /// Drags that leave the viewport continue reporting coordinates clamped to its edge.
    pub position: PixelPoint,
    /// Mouse buttons currently held after this event.
    pub buttons: Buttons,
    /// Keyboard modifiers held during this event.
    pub modifiers: Modifiers,
    /// Multi-click count for presses and releases (`1` for single click, `2` for double click,
    /// etc.), or `0` for move/leave events.
    pub clicks: u32,
}

/// Action reported by a [`PointerEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PointerKind {
    /// A mouse button was pressed.
    Press(MouseButton),
    /// A mouse button was released.
    Release(MouseButton),
    /// The cursor moved.
    Move,
    /// The cursor left the content viewport (for example, moved over the toolbar or menu).
    Leave,
}

/// Scroll event over a renderer's content, with deltas in viewport device pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WheelEvent {
    /// Cursor position in viewport device pixels.
    pub position: PixelPoint,
    /// Horizontal scroll distance in pixels (positive scrolls right, negative scrolls left).
    pub delta_x: i32,
    /// Vertical scroll distance in pixels (positive scrolls down, negative scrolls up).
    pub delta_y: i32,
    /// Keyboard modifiers held during the scroll (Shift typically scrolls horizontally).
    pub modifiers: Modifiers,
}

/// Keyboard press, repeat, or release event.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct KeyEvent {
    /// Logical key pressed, repeated, or released.
    pub key: Key,
    /// Active modifier and lock keys.
    pub modifiers: Modifiers,
    /// Whether this event is a press, auto-repeat, or release.
    ///
    /// Without the Kitty keyboard protocol, terminals only report presses.
    pub kind: KeyKind,
    /// Text produced by this key event, if any (e.g. `"A"` for Shift+A, `None` for F1 or releases).
    pub text: Option<String>,
    /// Shifted character in the active keyboard layout, when reported by the terminal.
    pub shifted: Option<char>,
    /// Unshifted character at the same physical position on a US QWERTY layout, when reported
    /// by the terminal, allowing shortcuts to work across layouts.
    pub base: Option<char>,
}

impl KeyEvent {
    /// Creates a key press event with no text or alternate key metadata.
    #[must_use]
    pub fn press(key: Key, modifiers: Modifiers) -> Self {
        Self {
            key,
            modifiers,
            kind: KeyKind::Press,
            text: None,
            shifted: None,
            base: None,
        }
    }

    /// Attaches generated text to this key event.
    #[must_use]
    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        self.text = Some(text.into());
        self
    }

    /// Sets the [`KeyKind`] (press, repeat, or release) on this event.
    #[must_use]
    pub fn with_kind(mut self, kind: KeyKind) -> Self {
        self.kind = kind;
        self
    }

    /// Creates the matching release event for this key (same key and modifiers, no text).
    #[must_use]
    pub fn release(&self) -> Self {
        Self {
            key: self.key,
            modifiers: self.modifiers,
            kind: KeyKind::Release,
            text: None,
            shifted: self.shifted,
            base: self.base,
        }
    }

    /// Returns the shifted character for a [`Key::Char`] event, using the terminal-reported
    /// shifted key when available or falling back to uppercase conversion.
    #[must_use]
    pub fn shifted_char(&self) -> Option<char> {
        let Key::Char(c) = self.key else {
            return None;
        };
        Some(
            self.shifted
                .unwrap_or_else(|| c.to_uppercase().next().unwrap_or(c)),
        )
    }
}

/// Lifecycle stage of a key event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyKind {
    /// Key was pressed down.
    Press,
    /// Key was held long enough to auto-repeat.
    Repeat,
    /// Key was released.
    Release,
}

/// A logical keyboard key.
///
/// Character keys use their unshifted character; named functional keys follow the Kitty
/// keyboard protocol specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Key {
    /// A character key identified by its unshifted character (e.g. `'a'` for both `a` and `A`).
    Char(char),
    /// Unidentified key, such as text committed by an input method (IME).
    Unidentified,
    /// Escape key.
    Escape,
    /// Enter / Return key.
    Enter,
    /// Tab key.
    Tab,
    /// Backspace key.
    Backspace,
    /// Insert key.
    Insert,
    /// Delete key.
    Delete,
    /// Left arrow key.
    Left,
    /// Right arrow key.
    Right,
    /// Up arrow key.
    Up,
    /// Down arrow key.
    Down,
    /// Page Up key.
    PageUp,
    /// Page Down key.
    PageDown,
    /// Home key.
    Home,
    /// End key.
    End,
    /// Caps Lock key.
    CapsLock,
    /// Scroll Lock key.
    ScrollLock,
    /// Num Lock key.
    NumLock,
    /// Print Screen key.
    PrintScreen,
    /// Pause / Break key.
    Pause,
    /// Context Menu key.
    Menu,
    /// Function key (`F1` through `F35`).
    F(u8),
    /// Numeric keypad key.
    Keypad(KeypadKey),
    /// Media control key.
    Media(MediaKey),
    /// Standalone modifier key press/release (reported when Kitty "report all keys" is enabled).
    Modifier(ModifierKey),
}

/// Numeric keypad keys from the Kitty keyboard protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
#[expect(missing_docs, reason = "variant names are self-explanatory")]
pub enum KeypadKey {
    /// Keypad digit (`0` through `9`).
    Digit(u8),
    Decimal,
    Divide,
    Multiply,
    Subtract,
    Add,
    Enter,
    Equal,
    Separator,
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Insert,
    Delete,
    Begin,
}

/// Media control keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
#[expect(missing_docs, reason = "variant names are self-explanatory")]
pub enum MediaKey {
    Play,
    Pause,
    PlayPause,
    Reverse,
    Stop,
    FastForward,
    Rewind,
    TrackNext,
    TrackPrevious,
    Record,
    LowerVolume,
    RaiseVolume,
    MuteVolume,
}

/// Standalone modifier keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
#[expect(missing_docs, reason = "variant names are self-explanatory")]
pub enum ModifierKey {
    LeftShift,
    LeftControl,
    LeftAlt,
    LeftSuper,
    LeftHyper,
    LeftMeta,
    RightShift,
    RightControl,
    RightAlt,
    RightSuper,
    RightHyper,
    RightMeta,
    IsoLevel3Shift,
    IsoLevel5Shift,
}

impl Key {
    /// Decodes a Kitty keyboard protocol key code into a [`Key`].
    ///
    /// Accepts Unicode code points and Kitty functional key numbers. Code `0` maps to
    /// [`Key::Unidentified`]; unassigned Private Use Area codes and control characters return `None`.
    #[must_use]
    pub fn from_kitty_code(code: u32) -> Option<Self> {
        Some(match code {
            0 => Self::Unidentified,
            27 => Self::Escape,
            13 => Self::Enter,
            9 => Self::Tab,
            127 => Self::Backspace,
            57358 => Self::CapsLock,
            57359 => Self::ScrollLock,
            57360 => Self::NumLock,
            57361 => Self::PrintScreen,
            57362 => Self::Pause,
            57363 => Self::Menu,
            57376..=57398 => Self::F(u8::try_from(code - 57376 + 13).ok()?),
            57399..=57408 => Self::Keypad(KeypadKey::Digit(u8::try_from(code - 57399).ok()?)),
            57409..=57427 => Self::Keypad(match code {
                57409 => KeypadKey::Decimal,
                57410 => KeypadKey::Divide,
                57411 => KeypadKey::Multiply,
                57412 => KeypadKey::Subtract,
                57413 => KeypadKey::Add,
                57414 => KeypadKey::Enter,
                57415 => KeypadKey::Equal,
                57416 => KeypadKey::Separator,
                57417 => KeypadKey::Left,
                57418 => KeypadKey::Right,
                57419 => KeypadKey::Up,
                57420 => KeypadKey::Down,
                57421 => KeypadKey::PageUp,
                57422 => KeypadKey::PageDown,
                57423 => KeypadKey::Home,
                57424 => KeypadKey::End,
                57425 => KeypadKey::Insert,
                57426 => KeypadKey::Delete,
                _ => KeypadKey::Begin,
            }),
            57428..=57440 => Self::Media(match code {
                57428 => MediaKey::Play,
                57429 => MediaKey::Pause,
                57430 => MediaKey::PlayPause,
                57431 => MediaKey::Reverse,
                57432 => MediaKey::Stop,
                57433 => MediaKey::FastForward,
                57434 => MediaKey::Rewind,
                57435 => MediaKey::TrackNext,
                57436 => MediaKey::TrackPrevious,
                57437 => MediaKey::Record,
                57438 => MediaKey::LowerVolume,
                57439 => MediaKey::RaiseVolume,
                _ => MediaKey::MuteVolume,
            }),
            57441..=57454 => Self::Modifier(match code {
                57441 => ModifierKey::LeftShift,
                57442 => ModifierKey::LeftControl,
                57443 => ModifierKey::LeftAlt,
                57444 => ModifierKey::LeftSuper,
                57445 => ModifierKey::LeftHyper,
                57446 => ModifierKey::LeftMeta,
                57447 => ModifierKey::RightShift,
                57448 => ModifierKey::RightControl,
                57449 => ModifierKey::RightAlt,
                57450 => ModifierKey::RightSuper,
                57451 => ModifierKey::RightHyper,
                57452 => ModifierKey::RightMeta,
                57453 => ModifierKey::IsoLevel3Shift,
                _ => ModifierKey::IsoLevel5Shift,
            }),
            // Reserve unassigned Private Use Area code points for future Kitty functional keys.
            57344..=63743 => return None,
            code => Self::Char(char::from_u32(code).filter(|c| !c.is_control())?),
        })
    }
}

impl fmt::Display for Key {
    /// Formats a human-readable key name (e.g. `a`, `Space`, `Enter`, `F5`, `Keypad 7`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Char(' ') => f.write_str("Space"),
            Self::Char(c) => write!(f, "{c}"),
            Self::F(n) => write!(f, "F{n}"),
            Self::Keypad(KeypadKey::Digit(n)) => write!(f, "Keypad {n}"),
            Self::Keypad(key) => write!(f, "Keypad {key:?}"),
            Self::Media(key) => write!(f, "{key:?}"),
            Self::Modifier(key) => write!(f, "{key:?}"),
            other => write!(f, "{other:?}"),
        }
    }
}

/// Bitmask of held modifier keys and active lock states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Modifiers(u8);

impl Modifiers {
    /// No modifiers active.
    pub const NONE: Self = Self(0);
    /// Shift key.
    pub const SHIFT: Self = Self(1);
    /// Alt key (Option on macOS).
    pub const ALT: Self = Self(2);
    /// Control key.
    pub const CTRL: Self = Self(4);
    /// Super key (Windows key or Command on macOS).
    pub const SUPER: Self = Self(8);
    /// Hyper key.
    pub const HYPER: Self = Self(16);
    /// Meta key.
    pub const META: Self = Self(32);
    /// Caps Lock active.
    pub const CAPS_LOCK: Self = Self(64);
    /// Num Lock active.
    pub const NUM_LOCK: Self = Self(128);

    /// Constructs modifiers from raw Kitty keyboard protocol bit flags.
    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    /// Returns the raw Kitty keyboard protocol bit flags.
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Returns `true` if all modifier bits in `other` are set.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Returns `true` if no modifiers or lock keys are active.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns a copy with Caps Lock and Num Lock cleared (useful when matching shortcuts).
    #[must_use]
    pub const fn without_locks(self) -> Self {
        Self(self.0 & !(Self::CAPS_LOCK.0 | Self::NUM_LOCK.0))
    }
}

impl BitOr for Modifiers {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl BitOrAssign for Modifiers {
    fn bitor_assign(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

impl fmt::Display for Modifiers {
    /// Formats active modifiers joined with `+` (for example, `Ctrl+Shift`), or empty if none.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names = [
            (Self::CTRL, "Ctrl"),
            (Self::ALT, "Alt"),
            (Self::SHIFT, "Shift"),
            (Self::SUPER, "Super"),
            (Self::HYPER, "Hyper"),
            (Self::META, "Meta"),
            (Self::CAPS_LOCK, "CapsLock"),
            (Self::NUM_LOCK, "NumLock"),
        ];
        let mut first = true;
        for (modifier, name) in names {
            if self.contains(modifier) {
                if !first {
                    f.write_str("+")?;
                }
                f.write_str(name)?;
                first = false;
            }
        }
        Ok(())
    }
}

/// A mouse button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MouseButton {
    /// Primary (left) button.
    Left,
    /// Middle button (scroll wheel click).
    Middle,
    /// Secondary (right) button.
    Right,
    /// Browser back button (X11 button 8).
    Back,
    /// Browser forward button (X11 button 9).
    Forward,
    /// Any other button, identified by its X11 button number.
    Other(u8),
}

/// Bitmask of currently held mouse buttons (left, middle, right, back, and forward).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Buttons(u8);

impl Buttons {
    /// No mouse buttons held.
    pub const NONE: Self = Self(0);

    const fn bit(button: MouseButton) -> u8 {
        match button {
            MouseButton::Left => 1,
            MouseButton::Middle => 2,
            MouseButton::Right => 4,
            MouseButton::Back => 8,
            MouseButton::Forward => 16,
            MouseButton::Other(_) => 0,
        }
    }

    /// Creates a button set containing only `button`.
    #[must_use]
    pub const fn of(button: MouseButton) -> Self {
        Self(Self::bit(button))
    }

    /// Returns a copy with `button` added.
    #[must_use]
    pub const fn with(self, button: MouseButton) -> Self {
        Self(self.0 | Self::bit(button))
    }

    /// Returns a copy with `button` removed.
    #[must_use]
    pub const fn without(self, button: MouseButton) -> Self {
        Self(self.0 & !Self::bit(button))
    }

    /// Returns `true` if `button` is held (always `false` for [`MouseButton::Other`]).
    #[must_use]
    pub const fn contains(self, button: MouseButton) -> bool {
        let bit = Self::bit(button);
        bit != 0 && self.0 & bit == bit
    }

    /// Returns `true` if no buttons are held.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Iterates over held buttons in order: left, middle, right, back, forward.
    pub fn iter(self) -> impl Iterator<Item = MouseButton> {
        [
            MouseButton::Left,
            MouseButton::Middle,
            MouseButton::Right,
            MouseButton::Back,
            MouseButton::Forward,
        ]
        .into_iter()
        .filter(move |&button| self.contains(button))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kitty_codes() {
        for (code, key) in [
            (0, Key::Unidentified),
            (97, Key::Char('a')),
            (27, Key::Escape),
            (13, Key::Enter),
            (9, Key::Tab),
            (127, Key::Backspace),
            (57358, Key::CapsLock),
            (57363, Key::Menu),
            (57376, Key::F(13)),
            (57398, Key::F(35)),
            (57399, Key::Keypad(KeypadKey::Digit(0))),
            (57408, Key::Keypad(KeypadKey::Digit(9))),
            (57414, Key::Keypad(KeypadKey::Enter)),
            (57427, Key::Keypad(KeypadKey::Begin)),
            (57428, Key::Media(MediaKey::Play)),
            (57440, Key::Media(MediaKey::MuteVolume)),
            (57441, Key::Modifier(ModifierKey::LeftShift)),
            (57454, Key::Modifier(ModifierKey::IsoLevel5Shift)),
            (0x10_ffff, Key::Char('\u{10ffff}')),
        ] {
            assert_eq!(Key::from_kitty_code(code), Some(key), "{code}");
        }
        // Unassigned private-use codes, controls, surrogates and out-of-range values.
        for code in [
            57344, 57357, 57364, 57375, 63743, 1, 31, 0x9b, 0xd800, 0x11_0000,
        ] {
            assert_eq!(Key::from_kitty_code(code), None, "{code}");
        }
    }

    #[test]
    fn modifiers() {
        let ctrl_shift = Modifiers::CTRL | Modifiers::SHIFT;
        assert_eq!(ctrl_shift.bits(), 5);
        assert!(ctrl_shift.contains(Modifiers::CTRL));
        assert!(!ctrl_shift.contains(Modifiers::ALT));
        assert_eq!(ctrl_shift.to_string(), "Ctrl+Shift");
        let mut locked = Modifiers::SHIFT;
        locked |= Modifiers::CAPS_LOCK | Modifiers::NUM_LOCK;
        assert_eq!(locked.without_locks(), Modifiers::SHIFT);
        assert!(Modifiers::NONE.is_empty());
        assert_eq!(Modifiers::NONE.to_string(), "");
        assert_eq!(
            Modifiers::from_bits(255).to_string(),
            "Ctrl+Alt+Shift+Super+Hyper+Meta+CapsLock+NumLock"
        );
    }

    #[test]
    fn key_names() {
        assert_eq!(Key::Char('a').to_string(), "a");
        assert_eq!(Key::Char(' ').to_string(), "Space");
        assert_eq!(Key::F(5).to_string(), "F5");
        assert_eq!(Key::Keypad(KeypadKey::Digit(7)).to_string(), "Keypad 7");
        assert_eq!(Key::Keypad(KeypadKey::Enter).to_string(), "Keypad Enter");
        assert_eq!(Key::PageUp.to_string(), "PageUp");
        assert_eq!(Key::Media(MediaKey::PlayPause).to_string(), "PlayPause");
    }

    #[test]
    fn key_events_are_built_up() {
        let event = KeyEvent::press(Key::Char('a'), Modifiers::SHIFT)
            .with_text("A")
            .with_kind(KeyKind::Repeat);
        assert_eq!(event.kind, KeyKind::Repeat);
        assert_eq!(event.text.as_deref(), Some("A"));
        assert_eq!((event.shifted, event.base), (None, None));
    }

    #[test]
    fn buttons_hold_the_five_named_buttons() {
        let held = Buttons::of(MouseButton::Left).with(MouseButton::Back);
        assert!(held.contains(MouseButton::Left) && held.contains(MouseButton::Back));
        assert!(!held.contains(MouseButton::Right));
        assert_eq!(
            held.iter().collect::<Vec<_>>(),
            [MouseButton::Left, MouseButton::Back]
        );
        let released = held.without(MouseButton::Left).without(MouseButton::Back);
        assert!(released.is_empty());
        assert_eq!(released, Buttons::NONE);
        // Other buttons are not tracked.
        let other = Buttons::NONE.with(MouseButton::Other(10));
        assert!(other.is_empty());
        assert!(!other.contains(MouseButton::Other(10)));
        assert_eq!(
            Buttons::of(MouseButton::Forward).without(MouseButton::Other(4)),
            Buttons::of(MouseButton::Forward)
        );
    }
}
