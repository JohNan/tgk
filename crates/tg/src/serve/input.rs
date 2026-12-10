//! Translates `tg serve` client input (cell coordinates, wheel deltas, key names) into `tgk`
//! `InputEvent`s with pixel coordinates and multi-click tracking.

use std::time::Instant;

use tgk::term::{Key, KeyEvent, Modifiers as KeyModifiers, MouseButton};
use tgk::{Buttons, CellSize, Clicks, InputEvent, PixelPoint, PixelSize, PointerEvent, WheelEvent};

use super::protocol::{Button, KeyPress, Modifiers, Pointer, PointerKind, Wheel};

#[derive(Debug, Default)]
pub(crate) struct InputState {
    buttons: Buttons,
    clicks: Clicks,
}

impl InputState {
    pub(crate) fn pointer(
        &mut self,
        pointer: &Pointer,
        size: PixelSize,
        cell: CellSize,
        ratio: f32,
        now: Instant,
    ) -> InputEvent {
        let position = pixel(pointer.x, pointer.y, size, cell);
        let modifiers = key_modifiers(pointer.modifiers);
        let (kind, clicks) = match pointer.kind {
            PointerKind::Move => (tgk::PointerKind::Move, 0),
            PointerKind::Leave => (tgk::PointerKind::Leave, 0),
            PointerKind::Press(button) => {
                let button = mouse_button(button);
                self.buttons = self.buttons.with(button);
                let at = (i64::from(position.x), i64::from(position.y));
                let clicks = self.clicks.press(button, at, ratio, now);
                (tgk::PointerKind::Press(button), clicks)
            }
            PointerKind::Release(button) => {
                let button = mouse_button(button);
                self.buttons = self.buttons.without(button);
                // Release carries the same click count as its matching press.
                (
                    tgk::PointerKind::Release(button),
                    self.clicks.count().max(1),
                )
            }
        };
        InputEvent::Pointer(PointerEvent {
            kind,
            position,
            buttons: self.buttons,
            modifiers,
            clicks,
        })
    }

    /// Synthesizes release events for any held mouse buttons (e.g. when focus leaves mid-drag).
    pub(crate) fn release_all(&mut self, size: PixelSize) -> Vec<InputEvent> {
        let held: Vec<MouseButton> = self.buttons.iter().collect();
        held.into_iter()
            .map(|button| {
                self.buttons = self.buttons.without(button);
                InputEvent::Pointer(PointerEvent {
                    kind: tgk::PointerKind::Release(button),
                    position: PixelPoint::new(size.width / 2, size.height / 2),
                    buttons: self.buttons,
                    modifiers: KeyModifiers::NONE,
                    clicks: 1,
                })
            })
            .collect()
    }

    /// Synthesizes a pointer-leave event so hover states (tooltips, links) clear on blur.
    pub(crate) fn leave(&self, size: PixelSize) -> InputEvent {
        InputEvent::Pointer(PointerEvent {
            kind: tgk::PointerKind::Leave,
            position: PixelPoint::new(size.width / 2, size.height / 2),
            buttons: self.buttons,
            modifiers: KeyModifiers::NONE,
            clicks: 0,
        })
    }
}

pub(crate) fn wheel(wheel: &Wheel, size: PixelSize, cell: CellSize) -> InputEvent {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "wheel cell deltas are small"
    )]
    let distance = |cells: f64, side: u32| (cells * f64::from(side)).round() as i32;
    InputEvent::Wheel(WheelEvent {
        position: pixel(wheel.x, wheel.y, size, cell),
        delta_x: distance(wheel.dx, cell.width_px),
        delta_y: distance(wheel.dy, cell.height_px),
        modifiers: key_modifiers(wheel.modifiers),
    })
}

pub(crate) fn key(key: &KeyPress) -> Vec<InputEvent> {
    let modifiers = key_modifiers(key.modifiers);
    let Some((name, text)) = named_key(&key.key) else {
        // Multi-character strings without Ctrl/Alt are treated as composed/pasted text.
        let typed = key.key.chars().count() > 1 && !key.modifiers.ctrl && !key.modifiers.alt;
        return if typed {
            vec![InputEvent::Text(key.key.clone())]
        } else {
            Vec::new()
        };
    };
    // Ctrl/Alt chords are shortcuts and should not insert literal text.
    let types = text.is_some() && !key.modifiers.ctrl && !key.modifiers.alt;
    let mut press = KeyEvent::press(name, modifiers);
    if let (true, Some(text)) = (types, text) {
        press = press.with_text(text);
    }
    let release = press.release();
    vec![InputEvent::Key(press), InputEvent::Key(release)]
}

fn named_key(name: &str) -> Option<(Key, Option<String>)> {
    let key = match name {
        "return" | "enter" => Key::Enter,
        "escape" => Key::Escape,
        "tab" => Key::Tab,
        "backspace" => Key::Backspace,
        "delete" => Key::Delete,
        "insert" => Key::Insert,
        "up" => Key::Up,
        "down" => Key::Down,
        "left" => Key::Left,
        "right" => Key::Right,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        "home" => Key::Home,
        "end" => Key::End,
        "space" => return Some((Key::Char(' '), Some(" ".to_owned()))),
        _ => {
            if let Some(number) = name.strip_prefix('f').and_then(|n| n.parse::<u8>().ok())
                && (1..=24).contains(&number)
            {
                return Some((Key::F(number), None));
            }
            let mut characters = name.chars();
            return match (characters.next(), characters.next()) {
                (Some(character), None) if !character.is_control() => Some((
                    Key::Char(character.to_lowercase().next().unwrap_or(character)),
                    Some(character.to_string()),
                )),
                _ => None,
            };
        }
    };
    Some((key, None))
}

fn pixel(x: f64, y: f64, size: PixelSize, cell: CellSize) -> PixelPoint {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to non-negative view pixel bounds"
    )]
    let at = |cells: f64, side: u32, limit: u32| {
        (cells * f64::from(side))
            .floor()
            .clamp(0.0, f64::from(limit.saturating_sub(1))) as u32
    };
    PixelPoint::new(
        at(x, cell.width_px, size.width),
        at(y, cell.height_px, size.height),
    )
}

fn mouse_button(button: Button) -> MouseButton {
    match button {
        Button::Left => MouseButton::Left,
        Button::Middle => MouseButton::Middle,
        Button::Right => MouseButton::Right,
    }
}

fn key_modifiers(modifiers: Modifiers) -> KeyModifiers {
    let mut bits = 0;
    if modifiers.shift {
        bits |= KeyModifiers::SHIFT.bits();
    }
    if modifiers.alt {
        bits |= KeyModifiers::ALT.bits();
    }
    if modifiers.ctrl {
        bits |= KeyModifiers::CTRL.bits();
    }
    KeyModifiers::from_bits(bits)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const CELL: CellSize = CellSize::new(16, 34);
    const SIZE: PixelSize = PixelSize::new(1600, 680);

    fn press(x: f64, y: f64) -> Pointer {
        Pointer {
            kind: PointerKind::Press(Button::Left),
            x,
            y,
            modifiers: Modifiers::default(),
        }
    }

    #[test]
    fn cells_become_pixels_inside_the_view() {
        let mut state = InputState::default();
        let now = Instant::now();
        let InputEvent::Pointer(event) = state.pointer(&press(2.5, 1.5), SIZE, CELL, 2.0, now)
        else {
            panic!("expected pointer event");
        };
        assert_eq!(event.position, PixelPoint::new(40, 51));
        assert!(event.buttons.contains(MouseButton::Left));
        let InputEvent::Pointer(outside) = state.pointer(&press(-3.0, 99.0), SIZE, CELL, 2.0, now)
        else {
            panic!("expected pointer event");
        };
        assert_eq!(outside.position, PixelPoint::new(0, 679));
    }

    #[test]
    fn quick_presses_in_one_place_count_as_clicks() {
        let mut state = InputState::default();
        let start = Instant::now();
        let clicks = |state: &mut InputState, pointer: &Pointer, at| match state
            .pointer(pointer, SIZE, CELL, 2.0, at)
        {
            InputEvent::Pointer(event) => event.clicks,
            _ => 0,
        };
        assert_eq!(clicks(&mut state, &press(5.0, 5.0), start), 1);
        let release = Pointer {
            kind: PointerKind::Release(Button::Left),
            ..press(5.0, 5.0)
        };
        assert_eq!(clicks(&mut state, &release, start), 1);
        let soon = start + Duration::from_millis(200);
        assert_eq!(clicks(&mut state, &press(5.1, 5.0), soon), 2);
        assert_eq!(clicks(&mut state, &release, soon), 2);
        let later = soon + Duration::from_secs(1);
        assert_eq!(clicks(&mut state, &press(5.0, 5.0), later), 1);
        assert!(
            state.release_all(SIZE).len() == 1,
            "expected button release"
        );
        assert_eq!(state.release_all(SIZE), []);
    }

    #[test]
    fn the_pointer_leaves_with_nothing_held() {
        let mut state = InputState::default();
        let _ = state.pointer(&press(5.0, 5.0), SIZE, CELL, 2.0, Instant::now());
        let _ = state.release_all(SIZE);
        let InputEvent::Pointer(leave) = state.leave(SIZE) else {
            panic!("expected pointer event");
        };
        assert_eq!(leave.kind, tgk::PointerKind::Leave);
        assert!(leave.buttons.is_empty(), "buttons should be released first");
    }

    #[test]
    fn the_wheel_scrolls_a_cell_a_row() {
        let event = wheel(
            &Wheel {
                x: 1.0,
                y: 1.0,
                dx: 0.0,
                dy: -2.0,
                modifiers: Modifiers::default(),
            },
            SIZE,
            CELL,
        );
        let InputEvent::Wheel(event) = event else {
            panic!("expected wheel event");
        };
        assert_eq!((event.delta_x, event.delta_y), (0, -68));
    }

    #[test]
    fn keys_are_pressed_and_released_typing_their_text() {
        let typed = key(&KeyPress {
            key: "A".to_owned(),
            modifiers: Modifiers {
                shift: true,
                ..Modifiers::default()
            },
        });
        let [InputEvent::Key(press), InputEvent::Key(release)] = typed.as_slice() else {
            panic!("expected press and release: {typed:?}");
        };
        assert_eq!(press.key, Key::Char('a'));
        assert_eq!(press.text.as_deref(), Some("A"));
        assert_eq!(release.text, None);
        let shortcut = key(&KeyPress {
            key: "r".to_owned(),
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
        });
        assert!(matches!(&shortcut[0], InputEvent::Key(press) if press.text.is_none()));
        assert!(
            matches!(&key(&KeyPress { key: "pagedown".to_owned(), modifiers: Modifiers::default() })[0],
            InputEvent::Key(press) if press.key == Key::PageDown)
        );
        assert!(
            matches!(&key(&KeyPress { key: "f5".to_owned(), modifiers: Modifiers::default() })[0],
            InputEvent::Key(press) if press.key == Key::F(5))
        );
        let nonsense = KeyPress {
            key: "nonsense".to_owned(),
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
        };
        assert_eq!(key(&nonsense), []);
    }

    #[test]
    fn several_characters_at_once_are_typed_as_text() {
        let typed = |key: &str, ctrl: bool| {
            super::key(&KeyPress {
                key: key.to_owned(),
                modifiers: Modifiers {
                    ctrl,
                    ..Modifiers::default()
                },
            })
        };
        assert_eq!(typed("Ada", false), [InputEvent::Text("Ada".to_owned())]);
        assert_eq!(typed("Ada", true), []);
        assert_eq!(typed("a", false).len(), 2, "expected press and release");
    }
}
