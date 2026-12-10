//! Translates between `tgk` input/cursor types and Ladybird's protocol values.
//!
//! Keyboard translation matches Ladybird's terminal view: key codes represent the unshifted key,
//! code points prefer the reported text over the key's default character, and text insertion is
//! enabled when the terminal reports text or when a character key is pressed without Ctrl, Alt, or
//! Super.

use tgk_core::{
    Buttons, Key, KeyEvent, KeyKind, KeypadKey, MediaKey, ModifierKey, Modifiers, MouseButton,
    PointerEvent, PointerKind, PointerShape, WheelEvent,
};

use crate::protocol::values::{key_code, key_modifier, mouse_button, standard_cursor};
use crate::protocol::{KeyEventType, KeyInput, MouseEventType, MouseInput, WheelInput};

/// Converts `tgk` modifiers to Ladybird's bitmask (Hyper, Meta, and lock keys have no equivalent).
pub(crate) fn modifiers(modifiers: Modifiers) -> u8 {
    [
        (Modifiers::SHIFT, key_modifier::Mod_Shift),
        (Modifiers::ALT, key_modifier::Mod_Alt),
        (Modifiers::CTRL, key_modifier::Mod_Ctrl),
        (Modifiers::SUPER, key_modifier::Mod_Super),
    ]
    .into_iter()
    .filter(|&(modifier, _)| modifiers.contains(modifier))
    .fold(key_modifier::Mod_None, |bits, (_, bit)| bits | bit)
}

/// Returns `(ladybird_key_code, is_keypad)` since Ladybird encodes keypad keys via `Mod_Keypad`.
pub(crate) fn key_code(key: Key) -> (u8, bool) {
    let code = match key {
        Key::Char(c) => char_code(c),
        Key::Escape => key_code::Key_Escape,
        Key::Enter => key_code::Key_Return,
        Key::Tab => key_code::Key_Tab,
        Key::Backspace => key_code::Key_Backspace,
        Key::Insert => key_code::Key_Insert,
        Key::Delete => key_code::Key_Delete,
        Key::Left => key_code::Key_Left,
        Key::Right => key_code::Key_Right,
        Key::Up => key_code::Key_Up,
        Key::Down => key_code::Key_Down,
        Key::PageUp => key_code::Key_PageUp,
        Key::PageDown => key_code::Key_PageDown,
        Key::Home => key_code::Key_Home,
        Key::End => key_code::Key_End,
        Key::CapsLock => key_code::Key_CapsLock,
        Key::ScrollLock => key_code::Key_ScrollLock,
        Key::NumLock => key_code::Key_NumLock,
        Key::PrintScreen => key_code::Key_PrintScreen,
        Key::Pause => key_code::Key_PauseBreak,
        Key::Menu => key_code::Key_Menu,
        // Ladybird only defines F1–F12.
        Key::F(number @ 1..=12) => key_code::Key_F1 + (number - 1),
        Key::Keypad(key) => return (keypad_code(key), true),
        Key::Media(key) => media_code(key),
        Key::Modifier(key) => modifier_code(key),
        _ => key_code::Key_Invalid,
    };
    (code, false)
}

/// Maps an unshifted character to a Ladybird key code, matching Ladybird's `code_point_to_key_code`.
fn char_code(c: char) -> u8 {
    use key_code as code;
    let offset = |first: char| u8::try_from(u32::from(c) - u32::from(first)).unwrap_or(0);
    match c {
        'a'..='z' => code::Key_A + offset('a'),
        'A'..='Z' => code::Key_A + offset('A'),
        '0'..='9' => code::Key_0 + offset('0'),
        '\u{8}' => code::Key_Backspace,
        '\t' => code::Key_Tab,
        '\n' => code::Key_Return,
        ' ' => code::Key_Space,
        '!' => code::Key_ExclamationPoint,
        '"' => code::Key_DoubleQuote,
        '#' => code::Key_Hashtag,
        '$' => code::Key_Dollar,
        '%' => code::Key_Percent,
        '&' => code::Key_Ampersand,
        '\'' => code::Key_Apostrophe,
        '(' => code::Key_LeftParen,
        ')' => code::Key_RightParen,
        '*' => code::Key_Asterisk,
        '+' => code::Key_Plus,
        ',' => code::Key_Comma,
        '-' => code::Key_Minus,
        '.' => code::Key_Period,
        '/' => code::Key_Slash,
        ':' => code::Key_Colon,
        ';' => code::Key_Semicolon,
        '<' => code::Key_LessThan,
        '=' => code::Key_Equal,
        '>' => code::Key_GreaterThan,
        '?' => code::Key_QuestionMark,
        '@' => code::Key_AtSign,
        '[' => code::Key_LeftBracket,
        ']' => code::Key_RightBracket,
        '\\' => code::Key_Backslash,
        '^' => code::Key_Circumflex,
        '_' => code::Key_Underscore,
        '{' => code::Key_LeftBrace,
        '}' => code::Key_RightBrace,
        '|' => code::Key_Pipe,
        '~' => code::Key_Tilde,
        '`' => code::Key_Backtick,
        _ => code::Key_Invalid,
    }
}

fn keypad_code(key: KeypadKey) -> u8 {
    use key_code as code;
    match key {
        KeypadKey::Digit(digit @ 0..=9) => code::Key_0 + digit,
        KeypadKey::Decimal => code::Key_Period,
        KeypadKey::Divide => code::Key_Slash,
        KeypadKey::Multiply => code::Key_Asterisk,
        KeypadKey::Subtract => code::Key_Minus,
        KeypadKey::Add => code::Key_Plus,
        KeypadKey::Enter => code::Key_Return,
        KeypadKey::Equal => code::Key_Equal,
        KeypadKey::Separator => code::Key_Comma,
        KeypadKey::Left => code::Key_Left,
        KeypadKey::Right => code::Key_Right,
        KeypadKey::Up => code::Key_Up,
        KeypadKey::Down => code::Key_Down,
        KeypadKey::PageUp => code::Key_PageUp,
        KeypadKey::PageDown => code::Key_PageDown,
        KeypadKey::Home => code::Key_Home,
        KeypadKey::End => code::Key_End,
        KeypadKey::Insert => code::Key_Insert,
        KeypadKey::Delete => code::Key_Delete,
        // Ladybird has no key code for Keypad Begin (center key with Num Lock off).
        _ => code::Key_Invalid,
    }
}

fn media_code(key: MediaKey) -> u8 {
    use key_code as code;
    match key {
        MediaKey::Play | MediaKey::Pause | MediaKey::PlayPause => code::Key_PlayPause,
        MediaKey::Stop => code::Key_Stop,
        MediaKey::TrackNext => code::Key_NextTrack,
        MediaKey::TrackPrevious => code::Key_PreviousTrack,
        MediaKey::LowerVolume => code::Key_VolumeDown,
        MediaKey::RaiseVolume => code::Key_VolumeUp,
        MediaKey::MuteVolume => code::Key_Mute,
        _ => code::Key_Invalid,
    }
}

fn modifier_code(key: ModifierKey) -> u8 {
    use key_code as code;
    match key {
        ModifierKey::LeftShift => code::Key_LeftShift,
        ModifierKey::RightShift => code::Key_RightShift,
        ModifierKey::LeftControl => code::Key_LeftControl,
        ModifierKey::RightControl => code::Key_RightControl,
        ModifierKey::LeftAlt => code::Key_LeftAlt,
        ModifierKey::RightAlt => code::Key_RightAlt,
        ModifierKey::LeftSuper | ModifierKey::LeftMeta => code::Key_LeftSuper,
        ModifierKey::RightSuper | ModifierKey::RightMeta => code::Key_RightSuper,
        ModifierKey::IsoLevel3Shift => code::Key_AltGr,
        _ => code::Key_Invalid,
    }
}

/// Fallback code point when the terminal did not report text (matches Ladybird's terminal view).
fn key_code_point(key: Key) -> u32 {
    match key {
        Key::Char(c) => u32::from(c),
        Key::Escape => 0x1b,
        Key::Enter | Key::Keypad(KeypadKey::Enter) => u32::from('\n'),
        Key::Tab => u32::from('\t'),
        Key::Backspace => 0x08,
        Key::Keypad(KeypadKey::Digit(digit)) => u32::from(b'0' + digit.min(9)),
        _ => 0,
    }
}

/// Converts a key event for Ladybird, returning `None` if it has neither a key code nor text.
pub(crate) fn key(event: &KeyEvent) -> Option<KeyInput> {
    let (code, keypad) = key_code(event.key);
    let text = event.text.as_deref().and_then(|text| text.chars().next());
    let held = event.modifiers.without_locks();
    // Suppress text insertion for Ctrl/Alt/Super shortcuts unless the terminal explicitly reported
    // text (e.g. Option+key composed characters on macOS).
    let shortcut = held.contains(Modifiers::CTRL)
        || held.contains(Modifiers::ALT)
        || held.contains(Modifiers::SUPER);
    let code_point = match text {
        Some(c) => u32::from(c),
        None => match event.key {
            Key::Char(c) if held.contains(Modifiers::SHIFT) && !c.is_control() => {
                u32::from(event.shifted_char().unwrap_or(c))
            }
            key => key_code_point(key),
        },
    };
    if code == key_code::Key_Invalid && code_point == 0 {
        return None;
    }
    let down = event.kind != KeyKind::Release;
    let mut bits = modifiers(event.modifiers);
    if keypad {
        bits |= key_modifier::Mod_Keypad;
    }
    Some(KeyInput {
        kind: if down {
            KeyEventType::Down
        } else {
            KeyEventType::Up
        },
        key: code,
        modifiers: bits,
        code_point,
        repeat: event.kind == KeyKind::Repeat,
        insert_text: down && code_point != 0 && (text.is_some() || !shortcut),
    })
}

fn button(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => mouse_button::Primary,
        MouseButton::Right => mouse_button::Secondary,
        MouseButton::Middle => mouse_button::Middle,
        MouseButton::Back => mouse_button::Backward,
        MouseButton::Forward => mouse_button::Forward,
        _ => mouse_button::None,
    }
}

fn buttons(held: Buttons) -> u8 {
    held.iter()
        .fold(mouse_button::None, |bits, held| bits | button(held))
}

/// Converts a pointer event for Ladybird, returning `None` for buttons Ladybird does not support.
pub(crate) fn pointer(event: &PointerEvent) -> Option<MouseInput> {
    let (kind, pressed) = match event.kind {
        PointerKind::Press(pressed) => (MouseEventType::Down, button(pressed)),
        PointerKind::Release(released) => (MouseEventType::Up, button(released)),
        PointerKind::Move => (MouseEventType::Move, mouse_button::None),
        PointerKind::Leave => (MouseEventType::Leave, mouse_button::None),
        _ => return None,
    };
    if matches!(kind, MouseEventType::Down | MouseEventType::Up) && pressed == mouse_button::None {
        return None;
    }
    Some(MouseInput {
        kind,
        x: event.position.x,
        y: event.position.y,
        button: pressed,
        buttons: buttons(event.buttons),
        modifiers: modifiers(event.modifiers),
        clicks: event.clicks,
    })
}

pub(crate) fn wheel(event: &WheelEvent) -> WheelInput {
    WheelInput {
        x: event.position.x,
        y: event.position.y,
        delta_x: f64::from(event.delta_x),
        delta_y: f64::from(event.delta_y),
        modifiers: modifiers(event.modifiers),
    }
}

pub(crate) fn shape(cursor: u8) -> PointerShape {
    use standard_cursor as cursors;
    match cursor {
        cursors::Crosshair | cursors::Eyedropper => PointerShape::Crosshair,
        cursors::IBeam => PointerShape::Text,
        cursors::ResizeHorizontal | cursors::ResizeColumn => PointerShape::EwResize,
        cursors::ResizeVertical | cursors::ResizeRow => PointerShape::NsResize,
        cursors::ResizeDiagonalTLBR => PointerShape::NwseResize,
        cursors::ResizeDiagonalBLTR => PointerShape::NeswResize,
        cursors::Hand => PointerShape::Pointer,
        cursors::Help => PointerShape::Help,
        cursors::OpenHand => PointerShape::Grab,
        cursors::Drag => PointerShape::Grabbing,
        cursors::DragCopy => PointerShape::Copy,
        cursors::DragLink => PointerShape::Alias,
        cursors::Move => PointerShape::Move,
        cursors::Wait => PointerShape::Wait,
        cursors::Progress => PointerShape::Progress,
        cursors::Disallowed => PointerShape::NotAllowed,
        cursors::ZoomIn => PointerShape::ZoomIn,
        cursors::ZoomOut => PointerShape::ZoomOut,
        // Arrow, hidden/none (which OSC 22 cannot represent), or unknown future cursors.
        _ => PointerShape::Default,
    }
}

#[cfg(test)]
mod tests {
    use tgk_core::PixelPoint;

    use super::*;

    fn press(key: Key, modifiers: Modifiers) -> KeyEvent {
        KeyEvent::press(key, modifiers)
    }

    fn translated(event: &KeyEvent) -> Option<(u8, u8, u32, bool)> {
        key(event).map(|input| {
            (
                input.key,
                input.modifiers,
                input.code_point,
                input.insert_text,
            )
        })
    }

    #[test]
    fn keys_map_to_ladybirds_codes() {
        use key_code::*;
        let table = [
            (Key::Char('a'), Key_A),
            (Key::Char('z'), Key_Z),
            (Key::Char('7'), Key_7),
            (Key::Char(' '), Key_Space),
            (Key::Char('/'), Key_Slash),
            (Key::Char('`'), Key_Backtick),
            (Key::Char('é'), Key_Invalid),
            (Key::Escape, Key_Escape),
            (Key::Enter, Key_Return),
            (Key::Tab, Key_Tab),
            (Key::Backspace, Key_Backspace),
            (Key::Insert, Key_Insert),
            (Key::Delete, Key_Delete),
            (Key::Left, Key_Left),
            (Key::Right, Key_Right),
            (Key::Up, Key_Up),
            (Key::Down, Key_Down),
            (Key::PageUp, Key_PageUp),
            (Key::PageDown, Key_PageDown),
            (Key::Home, Key_Home),
            (Key::End, Key_End),
            (Key::CapsLock, Key_CapsLock),
            (Key::ScrollLock, Key_ScrollLock),
            (Key::NumLock, Key_NumLock),
            (Key::PrintScreen, Key_PrintScreen),
            (Key::Pause, Key_PauseBreak),
            (Key::Menu, Key_Menu),
            (Key::F(1), Key_F1),
            (Key::F(5), Key_F5),
            (Key::F(12), Key_F12),
            (Key::F(13), Key_Invalid),
            (Key::Media(MediaKey::PlayPause), Key_PlayPause),
            (Key::Media(MediaKey::TrackNext), Key_NextTrack),
            (Key::Media(MediaKey::MuteVolume), Key_Mute),
            (Key::Media(MediaKey::Record), Key_Invalid),
            (Key::Modifier(ModifierKey::LeftShift), Key_LeftShift),
            (Key::Modifier(ModifierKey::RightControl), Key_RightControl),
            (Key::Modifier(ModifierKey::LeftSuper), Key_LeftSuper),
            (Key::Modifier(ModifierKey::IsoLevel3Shift), Key_AltGr),
            (Key::Modifier(ModifierKey::LeftHyper), Key_Invalid),
            (Key::Unidentified, Key_Invalid),
        ];
        for (key, code) in table {
            assert_eq!(key_code(key), (code, false), "{key:?}");
        }
        for (key, code) in [
            (KeypadKey::Digit(0), Key_0),
            (KeypadKey::Digit(9), Key_9),
            (KeypadKey::Enter, Key_Return),
            (KeypadKey::Add, Key_Plus),
            (KeypadKey::Decimal, Key_Period),
            (KeypadKey::Home, Key_Home),
            (KeypadKey::Begin, Key_Invalid),
        ] {
            assert_eq!(key_code(Key::Keypad(key)), (code, true), "{key:?}");
        }
        // Every function key maps to a valid Ladybird key code (or Key_Invalid for F13+).
        for number in 1..=35 {
            let (code, _) = key_code(Key::F(number));
            assert!(
                key_code::ALL
                    .iter()
                    .any(|&(_, value)| value == u32::from(code))
            );
        }
    }

    #[test]
    fn keys_carry_the_character_they_type() {
        use key_code::*;
        use key_modifier::*;
        // Reported text (e.g. from the kitty keyboard protocol).
        assert_eq!(
            translated(&press(Key::Char('1'), Modifiers::SHIFT).with_text("!")),
            Some((Key_1, Mod_Shift, u32::from('!'), true))
        );
        // Without reported text, fall back to the shifted character.
        assert_eq!(
            translated(&press(Key::Char('a'), Modifiers::SHIFT)),
            Some((Key_A, Mod_Shift, u32::from('A'), true))
        );
        let mut shifted = press(Key::Char('2'), Modifiers::SHIFT);
        shifted.shifted = Some('@');
        assert_eq!(translated(&shifted).map(|t| t.2), Some(u32::from('@')));
        // Shortcuts don't insert text, except when the terminal reports text (like macOS Option).
        assert_eq!(
            translated(&press(Key::Char('c'), Modifiers::CTRL)),
            Some((Key_C, Mod_Ctrl, u32::from('c'), false))
        );
        assert_eq!(
            translated(&press(Key::Char('b'), Modifiers::ALT)),
            Some((Key_B, Mod_Alt, u32::from('b'), false))
        );
        assert_eq!(
            translated(&press(Key::Char('b'), Modifiers::ALT).with_text("∫")),
            Some((Key_B, Mod_Alt, u32::from('∫'), true))
        );
        // Control characters for named keys match Ladybird's terminal view.
        assert_eq!(
            translated(&press(Key::Enter, Modifiers::NONE)),
            Some((Key_Return, Mod_None, u32::from('\n'), true))
        );
        assert_eq!(
            translated(&press(Key::Left, Modifiers::ALT)),
            Some((Key_Left, Mod_Alt, 0, false))
        );
        assert_eq!(
            translated(&press(
                Key::Keypad(KeypadKey::Digit(4)),
                Modifiers::NUM_LOCK
            )),
            Some((Key_4, Mod_Keypad, u32::from('4'), true))
        );
        // Unidentified keys with IME text still forward their text.
        assert_eq!(
            translated(&press(Key::Unidentified, Modifiers::NONE).with_text("é")),
            Some((Key_Invalid, Mod_None, u32::from('é'), true))
        );
        assert_eq!(translated(&press(Key::F(20), Modifiers::NONE)), None);
        let release = key(&press(Key::Char('a'), Modifiers::NONE).with_kind(KeyKind::Release))
            .expect("release event");
        assert_eq!(
            (release.kind, release.insert_text, release.repeat),
            (KeyEventType::Up, false, false)
        );
        let repeat = key(&press(Key::Char('a'), Modifiers::NONE)
            .with_text("a")
            .with_kind(KeyKind::Repeat))
        .expect("repeat event");
        assert_eq!(
            (repeat.kind, repeat.insert_text, repeat.repeat),
            (KeyEventType::Down, true, true)
        );
        assert_eq!(
            modifiers(Modifiers::from_bits(0xff)),
            Mod_Shift | Mod_Alt | Mod_Ctrl | Mod_Super
        );
    }

    #[test]
    fn pointer_and_wheel_events_carry_ladybirds_buttons() {
        let event = PointerEvent {
            kind: PointerKind::Press(MouseButton::Right),
            position: PixelPoint::new(10, 20),
            buttons: Buttons::of(MouseButton::Right).with(MouseButton::Left),
            modifiers: Modifiers::CTRL,
            clicks: 2,
        };
        assert_eq!(
            pointer(&event),
            Some(MouseInput {
                kind: MouseEventType::Down,
                x: 10,
                y: 20,
                button: mouse_button::Secondary,
                buttons: mouse_button::Primary | mouse_button::Secondary,
                modifiers: key_modifier::Mod_Ctrl,
                clicks: 2,
            })
        );
        let other = PointerEvent {
            kind: PointerKind::Release(MouseButton::Other(10)),
            ..event
        };
        assert_eq!(pointer(&other), None);
        let leave = PointerEvent {
            kind: PointerKind::Leave,
            ..event
        };
        assert_eq!(
            pointer(&leave).map(|input| (input.kind, input.button)),
            Some((MouseEventType::Leave, mouse_button::None))
        );
        let scroll = wheel(&WheelEvent {
            position: PixelPoint::new(1, 2),
            delta_x: 0,
            delta_y: -34,
            modifiers: Modifiers::SHIFT,
        });
        assert_eq!(
            (scroll.delta_y, scroll.modifiers),
            (-34.0, key_modifier::Mod_Shift)
        );
    }

    #[test]
    fn cursors_map_to_css_shapes() {
        use standard_cursor::*;
        for (cursor, expected) in [
            (Arrow, PointerShape::Default),
            (None, PointerShape::Default),
            (Hidden, PointerShape::Default),
            (IBeam, PointerShape::Text),
            (Hand, PointerShape::Pointer),
            (OpenHand, PointerShape::Grab),
            (Drag, PointerShape::Grabbing),
            (ResizeDiagonalTLBR, PointerShape::NwseResize),
            (Disallowed, PointerShape::NotAllowed),
            (ZoomOut, PointerShape::ZoomOut),
            (200, PointerShape::Default),
        ] {
            assert_eq!(shape(cursor), expected, "{cursor}");
        }
    }
}
