//! Tests for decoding terminal input sequences sent by Ghostty, kitty, and legacy terminals.

use super::*;
use crate::test_rng::Rng;
use tgk_core::{MediaKey, ModifierKey};

fn decode(bytes: &[u8]) -> Vec<TermEvent> {
    let mut decoder = Decoder::new();
    let mut events = Vec::new();
    decoder.feed(bytes, |event| events.push(event));
    decoder.flush_escape(|event| events.push(event));
    events
}

/// The one key event `bytes` decode to.
fn key(bytes: &[u8]) -> KeyEvent {
    match decode(bytes).as_slice() {
        [TermEvent::Key(key)] => key.clone(),
        other => panic!("{bytes:?}: {other:?}"),
    }
}

fn press(key: Key, modifiers: Modifiers) -> KeyEvent {
    KeyEvent::press(key, modifiers)
}

fn mouse(bytes: &[u8], pixels: bool) -> Option<MouseEvent> {
    let mut decoder = Decoder::new();
    decoder.set_pixel_mouse(pixels);
    let mut events = Vec::new();
    decoder.feed(bytes, |event| events.push(event));
    match events.as_slice() {
        [TermEvent::Mouse(mouse)] => Some(*mouse),
        [] => None,
        other => panic!("{bytes:?}: {other:?}"),
    }
}

fn unrecognized(bytes: &[u8]) -> bool {
    let mut decoder = Decoder::new();
    let mut events = Vec::new();
    decoder.feed(bytes, |event| events.push(event));
    events.is_empty() && decoder.stats().unrecognized > 0
}

const SHIFT: Modifiers = Modifiers::SHIFT;
const ALT: Modifiers = Modifiers::ALT;
const CTRL: Modifiers = Modifiers::CTRL;
const NONE: Modifiers = Modifiers::NONE;

#[test]
fn kitty_text_keys() {
    assert_eq!(key(b"\x1b[97u"), press(Key::Char('a'), NONE));
    // Shift+a with its text, as flags 8 and 16 report it.
    assert_eq!(
        key(b"\x1b[97;2;65u"),
        press(Key::Char('a'), SHIFT).with_text("A")
    );
    assert_eq!(
        key(b"\x1b[97;;97u"),
        press(Key::Char('a'), NONE).with_text("a")
    );
    assert_eq!(key(b"\x1b[97;5u"), press(Key::Char('a'), CTRL));
    let release = key(b"\x1b[97;1:3u");
    assert_eq!((release.kind, release.text), (KeyKind::Release, None));
    assert_eq!(key(b"\x1b[97;1:2u").kind, KeyKind::Repeat);
    // Alternate keys: shifted and base layout.
    let alternates = key(b"\x1b[1089:1057:99;6u");
    assert_eq!(alternates.key, Key::Char('с'));
    assert_eq!(
        (alternates.shifted, alternates.base),
        (Some('С'), Some('c'))
    );
    assert_eq!(alternates.modifiers, CTRL | SHIFT);
    let base_only = key(b"\x1b[1089::99;5u");
    assert_eq!((base_only.shifted, base_only.base), (None, Some('c')));
    // A text event without a key, and text of several code points.
    assert_eq!(
        key(b"\x1b[0;;229u"),
        press(Key::Unidentified, NONE).with_text("å")
    );
    assert_eq!(key(b"\x1b[0;;101:769u").text.as_deref(), Some("e\u{301}"));
}

#[test]
fn kitty_functional_keys() {
    for (bytes, expected) in [
        (&b"\x1b[27u"[..], press(Key::Escape, NONE)),
        (b"\x1b[13u", press(Key::Enter, NONE)),
        (b"\x1b[9;2u", press(Key::Tab, SHIFT)),
        (b"\x1b[127;5u", press(Key::Backspace, CTRL)),
        (b"\x1b[57376u", press(Key::F(13), NONE)),
        (
            b"\x1b[57399;129u",
            press(Key::Keypad(KeypadKey::Digit(0)), Modifiers::NUM_LOCK),
        ),
        (b"\x1b[57430u", press(Key::Media(MediaKey::PlayPause), NONE)),
        (
            b"\x1b[57441;2u",
            press(Key::Modifier(ModifierKey::LeftShift), SHIFT),
        ),
        (
            b"\x1b[57358;65u",
            press(Key::CapsLock, Modifiers::CAPS_LOCK),
        ),
    ] {
        assert_eq!(key(bytes), expected, "{bytes:?}");
    }
    let all = key(b"\x1b[97;256u");
    assert_eq!(all.modifiers, Modifiers::from_bits(255));
}

#[test]
fn malformed_kitty_keys_are_unrecognized() {
    for bytes in [
        &b"\x1b[97;0u"[..],
        b"\x1b[97;257u",
        b"\x1b[97;1:4u",
        b"\x1b[57344u",
        b"\x1b[97;1;7u",
        b"\x1b[97;1;97;1u",
        b"\x1b[u",
        b"\x1b[;5u",
    ] {
        assert!(unrecognized(bytes), "{bytes:?}");
    }
}

#[test]
fn tilde_keys() {
    for (bytes, expected) in [
        (&b"\x1b[2~"[..], press(Key::Insert, NONE)),
        (b"\x1b[3;5~", press(Key::Delete, CTRL)),
        (b"\x1b[5~", press(Key::PageUp, NONE)),
        (b"\x1b[6~", press(Key::PageDown, NONE)),
        (b"\x1b[7~", press(Key::Home, NONE)),
        (b"\x1b[8~", press(Key::End, NONE)),
        (b"\x1b[11~", press(Key::F(1), NONE)),
        (b"\x1b[13~", press(Key::F(3), NONE)),
        (b"\x1b[24;3~", press(Key::F(12), ALT)),
        (b"\x1b[29~", press(Key::Menu, NONE)),
        (b"\x1b[57427~", press(Key::Keypad(KeypadKey::Begin), NONE)),
    ] {
        assert_eq!(key(bytes), expected, "{bytes:?}");
    }
    assert_eq!(key(b"\x1b[15;2:3~").kind, KeyKind::Release);
    for bytes in [&b"\x1b[99~"[..], b"\x1b[~", b"\x1b[3;5;7~", b"\x1b[201~"] {
        assert!(unrecognized(bytes), "{bytes:?}");
    }
}

#[test]
fn letter_keys() {
    for (bytes, expected) in [
        (&b"\x1b[A"[..], press(Key::Up, NONE)),
        (b"\x1b[B", press(Key::Down, NONE)),
        (b"\x1b[1;3C", press(Key::Right, ALT)),
        (b"\x1b[;2D", press(Key::Left, SHIFT)),
        (b"\x1b[E", press(Key::Keypad(KeypadKey::Begin), NONE)),
        (b"\x1b[F", press(Key::End, NONE)),
        (b"\x1b[1;5H", press(Key::Home, CTRL)),
        (b"\x1b[1;2P", press(Key::F(1), SHIFT)),
        (b"\x1b[Q", press(Key::F(2), NONE)),
        // Legacy F3 with modifiers looks like a cursor position report.
        (b"\x1b[1;5R", press(Key::F(3), CTRL)),
        (b"\x1b[S", press(Key::F(4), NONE)),
        (b"\x1b[Z", press(Key::Tab, SHIFT)),
        (b"\x1b[1;3Z", press(Key::Tab, ALT | SHIFT)),
        (b"\x1bOA", press(Key::Up, NONE)),
        (b"\x1bOP", press(Key::F(1), NONE)),
        (b"\x1bOR", press(Key::F(3), NONE)),
    ] {
        assert_eq!(key(bytes), expected, "{bytes:?}");
    }
    assert_eq!(key(b"\x1b[1;5:3D").kind, KeyKind::Release);
    for bytes in [&b"\x1b[2;2A"[..], b"\x1b[1;2;3A", b"\x1bOx", b"\x1b[G"] {
        assert!(unrecognized(bytes), "{bytes:?}");
    }
}

#[test]
fn legacy_characters_and_controls() {
    assert_eq!(key(b"a"), press(Key::Char('a'), NONE).with_text("a"));
    assert_eq!(key(b"A"), press(Key::Char('a'), SHIFT).with_text("A"));
    assert_eq!(
        key("é".as_bytes()),
        press(Key::Char('é'), NONE).with_text("é")
    );
    assert_eq!(key(b" "), press(Key::Char(' '), NONE).with_text(" "));
    for (byte, expected) in [
        (b'\r', press(Key::Enter, NONE)),
        (b'\t', press(Key::Tab, NONE)),
        (0x7f, press(Key::Backspace, NONE)),
        (0x08, press(Key::Backspace, CTRL)),
        (0x00, press(Key::Char(' '), CTRL)),
        (0x01, press(Key::Char('a'), CTRL)),
        (b'\n', press(Key::Char('j'), CTRL)),
        (0x1a, press(Key::Char('z'), CTRL)),
        (0x1c, press(Key::Char('4'), CTRL)),
        (0x1f, press(Key::Char('7'), CTRL)),
    ] {
        assert_eq!(key(&[byte]), expected, "{byte:#04x}");
    }
}

#[test]
fn escape_and_alt() {
    assert_eq!(key(b"\x1b"), press(Key::Escape, NONE));
    assert_eq!(key(b"\x1b\x1b"), press(Key::Escape, ALT));
    // Alt and a key is a shortcut, which types no text.
    assert_eq!(key(b"\x1ba"), press(Key::Char('a'), ALT));
    assert_eq!(key(b"\x1bA"), press(Key::Char('a'), ALT | SHIFT));
    assert_eq!(key(b"\x1b\r"), press(Key::Enter, ALT));
    assert_eq!(key(b"\x1b\x7f"), press(Key::Backspace, ALT));
    assert_eq!(key("\x1bé".as_bytes()), press(Key::Char('é'), ALT));
    assert_eq!(key(b"\x1b["), press(Key::Char('['), ALT));
    assert_eq!(key(b"\x1bO"), press(Key::Char('o'), ALT | SHIFT));
    assert_eq!(key(b"\x1b\x1b[A"), press(Key::Up, ALT));
    // Alt with a key from space to `/` is a key at once, whatever follows: no terminal sends
    // an escape sequence with intermediates.
    let keys = |bytes: &[u8]| -> Vec<KeyEvent> {
        decode(bytes)
            .into_iter()
            .map(|event| match event {
                TermEvent::Key(key) => key,
                other => panic!("{other:?}"),
            })
            .collect()
    };
    let space = press(Key::Char(' '), NONE).with_text(" ");
    assert_eq!(
        keys(b"\x1b a"),
        [
            press(Key::Char(' '), ALT),
            press(Key::Char('a'), NONE).with_text("a"),
        ]
    );
    assert_eq!(
        keys(b"\x1b-  B"),
        [
            press(Key::Char('-'), ALT),
            space.clone(),
            space,
            press(Key::Char('b'), SHIFT).with_text("B"),
        ]
    );
    assert_eq!(
        keys(b"\x1b(\x1b("),
        [press(Key::Char('('), ALT), press(Key::Char('('), ALT)]
    );
    // A lone ESC before a terminal reply resolves as its own Escape key.
    let events = decode(b"\x1b\x1b[?62c");
    assert!(matches!(&events[0], TermEvent::Key(key) if key.key == Key::Escape));
    assert!(matches!(
        &events[1],
        TermEvent::Reply(Reply::DeviceAttributes(_))
    ));
    // The kitty protocol's Escape needs no pause.
    let mut decoder = Decoder::new();
    let mut events = Vec::new();
    decoder.feed(b"\x1b[27u", |event| events.push(event));
    assert!(!decoder.has_pending_escape());
    assert_eq!(events.len(), 1);
}

#[test]
fn pending_escapes_wait_for_a_pause() {
    let mut decoder = Decoder::new();
    let mut events = Vec::new();
    decoder.feed(b"\x1b", |event| events.push(event));
    assert!(events.is_empty() && decoder.has_pending_escape());
    decoder.feed(b"[", |event| events.push(event));
    assert!(events.is_empty() && decoder.has_pending_escape());
    // More input completes a sequence instead.
    decoder.feed(b"B", |event| events.push(event));
    assert!(matches!(&events[..], [TermEvent::Key(key)] if key.key == Key::Down));
    assert!(!decoder.has_pending_escape());
}

#[test]
fn alt_with_a_string_introducer_is_a_key_after_a_pause() {
    for (bytes, expected) in [
        (&b"\x1bP"[..], press(Key::Char('p'), ALT | SHIFT)),
        (b"\x1bX", press(Key::Char('x'), ALT | SHIFT)),
        (b"\x1b]", press(Key::Char(']'), ALT)),
        (b"\x1b^", press(Key::Char('^'), ALT)),
        (b"\x1b_", press(Key::Char('_'), ALT)),
    ] {
        assert_eq!(key(bytes), expected, "{bytes:?}");
    }
    // Keys typed after it, before the pause, are keys too, and so is everything after.
    let mut decoder = Decoder::new();
    let mut events = Vec::new();
    decoder.feed(b"\x1bPhi\r", |event| events.push(event));
    assert!(events.is_empty() && decoder.has_pending_escape());
    decoder.flush_escape(|event| events.push(event));
    decoder.feed(b"!", |event| events.push(event));
    let keys: Vec<KeyEvent> = events
        .into_iter()
        .map(|event| match event {
            TermEvent::Key(key) => key,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        keys,
        [
            press(Key::Char('p'), ALT | SHIFT),
            press(Key::Char('h'), NONE).with_text("h"),
            press(Key::Char('i'), NONE).with_text("i"),
            press(Key::Enter, NONE),
            press(Key::Char('!'), NONE).with_text("!"),
        ]
    );
}

#[test]
fn pauses_inside_a_paste_change_nothing() {
    let mut decoder = Decoder::new();
    let mut events = Vec::new();
    for piece in [&b"\x1b[200~ab\x1b["[..], b"201~"] {
        decoder.feed(piece, |event| events.push(event));
        assert!(!decoder.has_pending_escape());
        decoder.flush_escape(|event| events.push(event));
    }
    assert!(matches!(&events[..], [TermEvent::Paste(text)] if text == "ab"));
}

#[test]
fn mouse_reports_in_cells() {
    let at = |col, row| MousePosition::Cell { col, row };
    let event = |kind, modifiers, position| MouseEvent {
        kind,
        modifiers,
        position,
    };
    assert_eq!(
        mouse(b"\x1b[<0;10;5M", false),
        Some(event(MouseKind::Press(MouseButton::Left), NONE, at(9, 4)))
    );
    assert_eq!(
        mouse(b"\x1b[<0;10;5m", false),
        Some(event(MouseKind::Release(MouseButton::Left), NONE, at(9, 4)))
    );
    assert_eq!(
        mouse(b"\x1b[<2;1;1M", false),
        Some(event(MouseKind::Press(MouseButton::Right), NONE, at(0, 0)))
    );
    assert_eq!(
        mouse(b"\x1b[<1;1;1M", false).unwrap().kind,
        MouseKind::Press(MouseButton::Middle)
    );
    assert_eq!(
        mouse(b"\x1b[<32;11;5M", false),
        Some(event(
            MouseKind::Move(Some(MouseButton::Left)),
            NONE,
            at(10, 4)
        ))
    );
    assert_eq!(
        mouse(b"\x1b[<35;12;6M", false),
        Some(event(MouseKind::Move(None), NONE, at(11, 5)))
    );
    for (code, direction) in [
        (64, ScrollDirection::Up),
        (65, ScrollDirection::Down),
        (66, ScrollDirection::Left),
        (67, ScrollDirection::Right),
    ] {
        let bytes = format!("\x1b[<{code};3;4M");
        assert_eq!(
            mouse(bytes.as_bytes(), false).unwrap().kind,
            MouseKind::Scroll(direction)
        );
    }
    assert_eq!(
        mouse(b"\x1b[<20;1;1M", false).unwrap().modifiers,
        CTRL | SHIFT
    );
    assert_eq!(mouse(b"\x1b[<8;1;1M", false).unwrap().modifiers, ALT);
    assert_eq!(
        mouse(b"\x1b[<128;1;1M", false).unwrap().kind,
        MouseKind::Press(MouseButton::Back)
    );
    assert_eq!(
        mouse(b"\x1b[<129;1;1m", false).unwrap().kind,
        MouseKind::Release(MouseButton::Forward)
    );
    assert_eq!(
        mouse(b"\x1b[<130;1;1M", false).unwrap().kind,
        MouseKind::Press(MouseButton::Other(10))
    );
}

#[test]
fn mouse_reports_in_pixels() {
    // Ghostty reports positions over its padding as negative coordinates.
    assert_eq!(
        mouse(b"\x1b[<35;-4;12M", true),
        Some(MouseEvent {
            kind: MouseKind::Move(None),
            modifiers: NONE,
            position: MousePosition::Pixel { x: -4, y: 12 },
        })
    );
    assert_eq!(
        mouse(b"\x1b[<0;0;0M", true).unwrap().position,
        MousePosition::Pixel { x: 0, y: 0 }
    );
}

#[test]
fn iterm2_mouse_points_become_device_pixels() {
    // iTerm2 reports one-based points: two device pixels each on a Retina display.
    let mut decoder = Decoder::new();
    decoder.set_pixel_mouse(true);
    decoder.set_mouse_point_scale(Some(200));
    let mut events = Vec::new();
    decoder.feed(b"\x1b[<0;1;1M\x1b[<0;11;21M", |event| events.push(event));
    // After moving to a 1× display, a new cell-size report updates the scale to 1.
    decoder.feed(
        b"\x1b]1337;ReportCellSize=17;7;1\x1b\\\x1b[<0;11;21M",
        |event| events.push(event),
    );
    let positions: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            TermEvent::Mouse(mouse) => Some(mouse.position),
            _ => None,
        })
        .collect();
    assert_eq!(
        positions,
        [
            MousePosition::Pixel { x: 0, y: 0 },
            MousePosition::Pixel { x: 20, y: 40 },
            MousePosition::Pixel { x: 10, y: 20 },
        ]
    );
    // The report itself still reaches the application.
    assert!(
        events
            .iter()
            .any(|event| matches!(event, TermEvent::Reply(Reply::CellPoints(_))))
    );
    // Terminals that report device pixels ignore cell-size reports.
    let mut decoder = Decoder::new();
    decoder.set_pixel_mouse(true);
    let mut events = Vec::new();
    decoder.feed(
        b"\x1b]1337;ReportCellSize=17;7;2\x1b\\\x1b[<0;11;21M",
        |event| events.push(event),
    );
    assert!(matches!(
        events.last(),
        Some(TermEvent::Mouse(MouseEvent {
            position: MousePosition::Pixel { x: 11, y: 21 },
            ..
        }))
    ));
    // Out-of-range positions are dropped rather than wrapping.
    let mut decoder = Decoder::new();
    decoder.set_pixel_mouse(true);
    decoder.set_mouse_point_scale(Some(u32::MAX));
    let mut events = Vec::new();
    decoder.feed(b"\x1b[<0;-2147483648;1M", |event| events.push(event));
    assert!(events.is_empty(), "{events:?}");
}

#[test]
fn malformed_mouse_reports_are_unrecognized() {
    for bytes in [
        &b"\x1b[<0;0;1M"[..],
        b"\x1b[<0;1M",
        b"\x1b[<0;1;1;1M",
        b"\x1b[<3;1;1M",
        b"\x1b[<64;1;1m",
        b"\x1b[<96;1;1M",
        b"\x1b[<0;70000;1M",
    ] {
        assert!(unrecognized(bytes), "{bytes:?}");
    }
}

#[test]
fn focus() {
    assert!(matches!(decode(b"\x1b[I")[..], [TermEvent::Focus(true)]));
    assert!(matches!(decode(b"\x1b[O")[..], [TermEvent::Focus(false)]));
}

#[test]
fn bracketed_paste() {
    let events = decode(b"\x1b[200~hello\r\nworld\rx\n\ty\x1b[31m!\x1b[201~z");
    match events.as_slice() {
        [TermEvent::Paste(text), TermEvent::Key(key)] => {
            assert_eq!(text, "hello\nworld\nx\n\ty!");
            assert_eq!(key.key, Key::Char('z'));
        }
        other => panic!("{other:?}"),
    }
    // A line feed joins a carriage return only right after it.
    for (bytes, expected) in [
        (&b"a\r\nb"[..], "a\nb"),
        (b"a\r\x1b[0m\nb", "a\n\nb"),
        (b"a\r\x07\nb", "a\n\nb"),
        (b"a\r\rb", "a\n\nb"),
        (b"a\n\rb", "a\n\nb"),
    ] {
        let events = decode(&[b"\x1b[200~", bytes, b"\x1b[201~"].concat());
        assert!(
            matches!(&events[..], [TermEvent::Paste(text)] if text == expected),
            "{bytes:?}: {events:?}"
        );
    }
    // A paste split across reads, with an escape that is not a key.
    let mut decoder = Decoder::new();
    let mut events = Vec::new();
    for piece in [&b"\x1b[200~ab"[..], b"\x1b", b"cd\x1b[201", b"~"] {
        decoder.feed(piece, |event| events.push(event));
    }
    assert!(matches!(&events[..], [TermEvent::Paste(text)] if text == "abd"));
}

#[test]
fn pastes_are_bounded() {
    let mut decoder = Decoder::with_paste_limit(5);
    let mut events = Vec::new();
    decoder.feed("\x1b[200~abcé€fgh\x1b[201~".as_bytes(), |event| {
        events.push(event);
    });
    assert!(matches!(&events[..], [TermEvent::Paste(text)] if text == "abcé"));
    assert_eq!(decoder.stats().truncated_pastes, 1);
}

#[test]
fn replies_and_reports() {
    assert!(matches!(
        decode(b"\x1b[?62;22;52c")[..],
        [TermEvent::Reply(Reply::DeviceAttributes(_))]
    ));
    assert!(matches!(
        decode(b"\x1b_Gi=31;OK\x1b\\")[..],
        [TermEvent::Reply(Reply::Graphics(_))]
    ));
    assert!(matches!(
        decode(b"\x1bP>|ghostty 1.4.0\x1b\\")[..],
        [TermEvent::Reply(Reply::Version(_))]
    ));
    assert!(matches!(
        decode(b"\x1b]11;rgb:1d1d/1f1f/2121\x1b\\")[..],
        [TermEvent::Reply(Reply::Color(_))]
    ));
    match decode(b"\x1b[48;56;200;1904;3200t").as_slice() {
        [TermEvent::Resize(size)] => {
            assert_eq!(size.grid, GridSize::new(200, 56));
            assert_eq!(size.pixels, Some(PixelSize::new(3200, 1904)));
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        decode(b"\x1b[?997;1n")[..],
        [TermEvent::ColorScheme(ColorScheme::Dark)]
    ));
    assert!(matches!(
        decode(b"\x1b[?997;2n")[..],
        [TermEvent::ColorScheme(ColorScheme::Light)]
    ));
    assert!(matches!(
        decode(b"\x1b[?999;2n")[..],
        [TermEvent::Visible(false)]
    ));
    assert!(matches!(
        decode(b"\x1b[?12;40;1R")[..],
        [TermEvent::Reply(Reply::CursorPosition {
            row: 11,
            col: 39,
            extended: true
        })]
    ));
}

#[test]
fn plain_cursor_reports_are_read_only_while_awaited() {
    let mut decoder = Decoder::new();
    let mut events = Vec::new();
    // Unasked, Shift+F3 is a key, and a report of another row is nothing.
    decoder.feed(b"\x1b[1;2R\x1b[12;40R", |event| events.push(event));
    assert!(
        matches!(&events[..], [TermEvent::Key(key)] if *key == press(Key::F(3), SHIFT)),
        "{events:?}"
    );
    assert_eq!(decoder.stats().unrecognized, 1);

    // Two asked for: the next two are answers, on the first row too, whatever comes between;
    // then Shift+F3 is a key again.
    events.clear();
    decoder.await_cursor_reports(1);
    decoder.await_cursor_reports(1);
    decoder.feed(b"\x1b[12;40Ra\x1b[1;2R\x1b[1;2R", |event| {
        events.push(event);
    });
    match &events[..] {
        [
            TermEvent::Reply(Reply::CursorPosition {
                row: 11,
                col: 39,
                extended: false,
            }),
            TermEvent::Key(a),
            TermEvent::Reply(Reply::CursorPosition {
                row: 0,
                col: 1,
                extended: false,
            }),
            TermEvent::Key(f3),
        ] => {
            assert_eq!(*a, press(Key::Char('a'), NONE).with_text("a"));
            assert_eq!(*f3, press(Key::F(3), SHIFT));
        }
        other => panic!("{other:?}"),
    }

    // Forgotten, an awaited report is a key again.
    events.clear();
    decoder.await_cursor_reports(1);
    decoder.forget_cursor_reports();
    decoder.feed(b"\x1b[1;2R", |event| events.push(event));
    assert!(
        matches!(&events[..], [TermEvent::Key(key)] if *key == press(Key::F(3), SHIFT)),
        "{events:?}"
    );

    // For a terminal asked with CPR, an extended report is the probe's, late: dropped, and not
    // counted as unrecognized.
    events.clear();
    let unrecognized = decoder.stats().unrecognized;
    decoder.set_extended_cursor_reports(false);
    decoder.feed(b"\x1b[?3;4;1R", |event| events.push(event));
    assert!(events.is_empty(), "{events:?}");
    assert_eq!(decoder.stats().unrecognized, unrecognized);
    decoder.set_extended_cursor_reports(true);

    // Extended reports need no awaiting and use none up.
    events.clear();
    decoder.await_cursor_reports(1);
    decoder.feed(b"\x1b[?3;4;1R\x1b[5;6R", |event| events.push(event));
    assert!(
        matches!(
            &events[..],
            [
                TermEvent::Reply(Reply::CursorPosition {
                    row: 2,
                    col: 3,
                    extended: true,
                }),
                TermEvent::Reply(Reply::CursorPosition {
                    row: 4,
                    col: 5,
                    extended: false,
                }),
            ]
        ),
        "{events:?}"
    );
}

#[test]
fn unknown_sequences_are_counted() {
    let mut decoder = Decoder::new();
    let mut events = Vec::new();
    decoder.feed(b"\x1b[?1049h\x1b]2;title\x1b\\\x1b_Xjunk\x1b\\x", |event| {
        events.push(event);
    });
    assert_eq!(events.len(), 1);
    assert_eq!(decoder.stats().unrecognized, 3);
}

#[test]
fn random_input_never_panics_and_chunking_does_not_matter() {
    let mut rng = Rng::new(0x5eed_0501);
    let alphabet =
        b"\x1b\x1b\x1b[[<;;:0123456789u~ABCDHMmPRSZIOn?$y_GiP>|\\]1t\r\n\x7f\x08a\xc3\xa9-";
    for _ in 0..3000 {
        let len = rng.index(60);
        let input: Vec<u8> = (0..len)
            .map(|_| alphabet[rng.index(alphabet.len())])
            .collect();
        let whole: Vec<String> = decode(&input)
            .iter()
            .map(|event| format!("{event:?}"))
            .collect();
        let mut decoder = Decoder::new();
        let mut pieces = Vec::new();
        let mut rest = &input[..];
        while !rest.is_empty() {
            let (piece, tail) = rest.split_at(1 + rng.index(rest.len()));
            decoder.feed(piece, |event| pieces.push(format!("{event:?}")));
            rest = tail;
        }
        decoder.flush_escape(|event| pieces.push(format!("{event:?}")));
        assert_eq!(pieces, whole, "{input:?}");
    }
}
