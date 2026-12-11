//! Pure streaming decoder turning raw terminal input bytes into [`TermEvent`]s.
//!
//! [`Decoder`] handles Kitty keyboard protocol reports (`CSI … u`, `CSI … ~`, `CSI 1 ; … letter`
//! with event types, alternate keys, and associated text), legacy key encodings (UTF-8 characters,
//! C0 controls, `ESC`-prefixed Alt combinations, `SS3`), SGR and SGR-Pixels mouse reports, focus
//! events, bracketed pastes, and terminal replies parsed by [`tgk_protocol::reply`].
//!
//! Legacy encodings have inherent ambiguities — `Ctrl+I` collides with `Tab`, `Ctrl+M` with
//! `Enter`, and `Alt+[` (`ESC [`) looks like a `CSI` start until a timeout resolves it via
//! [`Decoder::flush_escape`]. Plain cursor position replies (`CSI row ; col R`) also collide with
//! legacy modified `F3`, so they are only parsed as replies while awaited via
//! [`Decoder::await_cursor_reports`].

use tgk_core::{
    ColorScheme, GridSize, Key, KeyEvent, KeyKind, KeypadKey, Modifiers, MouseButton, PixelSize,
};
use tgk_protocol::parser::{Csi, Param, Parser, Stats, Token, decimal};
use tgk_protocol::reply::{Reply, Scheme, plain_cursor_position};

use crate::event::TermEvent;
use crate::mouse::{MouseEvent, MouseKind, MousePosition, ScrollDirection};
use crate::tty::WindowSize;

/// Default maximum bracketed paste size in bytes (4 MiB).
pub const DEFAULT_PASTE_LIMIT: usize = 4 * 1024 * 1024;

const MAX_KEY_TEXT: usize = 32;

/// Streaming decoder that turns raw terminal input bytes into [`TermEvent`]s.
#[derive(Debug, Clone)]
pub struct Decoder {
    parser: Parser,
    state: State,
}

/// Counters for dropped, unrecognized, or truncated input seen by a [`Decoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DecoderStats {
    /// Low-level tokenizer error counters.
    pub tokens: Stats,
    /// Well-formed sequences not matching any known key, mouse report, or reply.
    pub unrecognized: u64,
    /// Bracketed pastes truncated at the paste size limit.
    pub truncated_pastes: u64,
}

#[derive(Debug, Clone)]
struct State {
    paste: Option<Paste>,
    paste_limit: usize,
    alt_pending: bool,
    pixel_mouse: bool,
    /// Device pixels per point (in hundredths) when pixel mouse reports use points.
    mouse_point_scale: Option<u32>,
    cursor_reports: u32,
    extended_cursor_reports: bool,
    unrecognized: u64,
    truncated_pastes: u64,
}

#[derive(Debug, Clone, Default)]
struct Paste {
    text: String,
    truncated: bool,
    /// Tracks a preceding CR so a following LF folds into one `\n`.
    after_cr: bool,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    /// Creates a decoder using [`DEFAULT_PASTE_LIMIT`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_paste_limit(DEFAULT_PASTE_LIMIT)
    }

    /// Creates a decoder that truncates bracketed pastes beyond `limit` bytes.
    #[must_use]
    pub fn with_paste_limit(limit: usize) -> Self {
        Self {
            parser: Parser::for_input(),
            state: State {
                paste: None,
                paste_limit: limit,
                alt_pending: false,
                pixel_mouse: false,
                mouse_point_scale: None,
                cursor_reports: 0,
                extended_cursor_reports: true,
                unrecognized: 0,
                truncated_pastes: 0,
            },
        }
    }

    /// Toggles interpreting SGR mouse coordinates as device pixels (mode 1016) instead of cells.
    pub fn set_pixel_mouse(&mut self, on: bool) {
        self.state.pixel_mouse = on;
    }

    /// Sets the display scale (device pixels per point, in hundredths) for terminals like iTerm2
    /// that report SGR-Pixels mouse positions in one-based points. Pass `None` if the terminal
    /// already reports device pixels; see [`Capabilities::mouse_point_scale`].
    ///
    /// While a scale is active, incoming iTerm2 cell-size reports update it automatically as the
    /// window moves between displays.
    ///
    /// [`Capabilities::mouse_point_scale`]: crate::Capabilities::mouse_point_scale
    pub fn set_mouse_point_scale(&mut self, scale: Option<u32>) {
        self.state.mouse_point_scale = scale;
    }

    /// Expects `count` additional plain `CPR` replies (`CSI row ; col R`).
    ///
    /// While the counter is non-zero, matching sequences decode as [`Reply::CursorPosition`]
    /// instead of legacy modified `F3`.
    pub fn await_cursor_reports(&mut self, count: u32) {
        self.state.cursor_reports = self.state.cursor_reports.saturating_add(count);
    }

    /// Controls whether `DECXCPR` replies (`CSI ? row ; col R`) are emitted (default: `true`).
    ///
    /// Set to `false` when using plain `CPR` so a late `DECXCPR` reply from startup probing is
    /// silently discarded.
    pub fn set_extended_cursor_reports(&mut self, on: bool) {
        self.state.extended_cursor_reports = on;
    }

    /// Resets the expected plain `CPR` counter to zero.
    pub fn forget_cursor_reports(&mut self) {
        self.state.cursor_reports = 0;
    }

    /// Feeds raw input `bytes` into the decoder, invoking `emit` for each decoded [`TermEvent`].
    pub fn feed(&mut self, bytes: &[u8], mut emit: impl FnMut(TermEvent)) {
        let state = &mut self.state;
        self.parser
            .advance(bytes, |token| state.token(token, &mut emit));
    }

    /// Returns `true` if a short incomplete escape sequence or pending `ESC` prefix is waiting for
    /// more bytes or a timeout flush via [`Decoder::flush_escape`].
    ///
    /// Always `false` while inside a bracketed paste.
    #[must_use]
    pub fn has_pending_escape(&self) -> bool {
        self.state.paste.is_none() && (self.parser.has_pending_escape() || self.state.alt_pending)
    }

    /// Resolves any pending escape sequence after an input pause into legacy `Escape` or `Alt+key`
    /// events.
    pub fn flush_escape(&mut self, mut emit: impl FnMut(TermEvent)) {
        if self.state.paste.is_some() {
            return;
        }
        let state = &mut self.state;
        self.parser
            .flush_escape(|token| state.token(token, &mut emit));
        if state.alt_pending {
            state.alt_pending = false;
            emit(TermEvent::Key(KeyEvent::press(
                Key::Escape,
                Modifiers::NONE,
            )));
        }
    }

    /// Returns cumulative decoder error and truncation statistics.
    #[must_use]
    pub fn stats(&self) -> DecoderStats {
        DecoderStats {
            tokens: self.parser.stats(),
            unrecognized: self.state.unrecognized,
            truncated_pastes: self.state.truncated_pastes,
        }
    }
}

impl State {
    fn token(&mut self, token: Token<'_>, emit: &mut impl FnMut(TermEvent)) {
        if self.paste.is_some() {
            self.paste_token(token, emit);
            return;
        }
        if self.alt_pending {
            self.alt_pending = false;
            if token == Token::Control(0x1b) {
                // ESC ESC: Alt+Escape.
                emit(TermEvent::Key(KeyEvent::press(Key::Escape, Modifiers::ALT)));
                return;
            }
            match self.decode(token) {
                Some(TermEvent::Key(key)) => emit(TermEvent::Key(with_alt(key))),
                other => {
                    emit(TermEvent::Key(KeyEvent::press(
                        Key::Escape,
                        Modifiers::NONE,
                    )));
                    if let Some(event) = other {
                        emit(event);
                    }
                }
            }
            return;
        }
        if let Some(event) = self.decode(token) {
            emit(event);
        }
    }

    /// What a token stands for, if it stands for an event by itself: not the start of
    /// something later tokens complete, such as an `ESC` prefix or a paste, nor something
    /// unrecognized, which is counted.
    fn decode(&mut self, token: Token<'_>) -> Option<TermEvent> {
        let event = match token {
            Token::Control(0x1b) => {
                self.alt_pending = true;
                return None;
            }
            Token::Csi(csi) if is_paste_marker(&csi, b"200") => {
                // The paste is reported when it ends.
                self.paste = Some(Paste::default());
                return None;
            }
            // For a terminal asked with CPR, the late answer to the probe's DECXCPR: dropped.
            Token::Csi(csi)
                if !self.extended_cursor_reports
                    && (csi.private, csi.final_byte) == (Some(b'?'), b'R') =>
            {
                return None;
            }
            Token::Char(c) => Some(TermEvent::Key(legacy_char(c))),
            Token::Control(byte) => legacy_control(byte).map(TermEvent::Key),
            Token::Esc(esc) if esc.intermediates.is_empty() => {
                // ESC and a printable character: Alt and that key.
                Some(TermEvent::Key(with_alt(legacy_char(char::from(
                    esc.final_byte,
                )))))
            }
            Token::Ss3(byte) => {
                letter_key(byte).map(|key| TermEvent::Key(KeyEvent::press(key, Modifiers::NONE)))
            }
            Token::Csi(csi) => self.csi(&csi),
            other => {
                let reply = Reply::parse(&other);
                if let Some(Reply::CellPoints(points)) = &reply
                    && let Some(scale) = &mut self.mouse_point_scale
                {
                    *scale = points.scale;
                }
                reply.map(reply_event)
            }
        };
        if event.is_none() {
            self.unrecognized += 1;
        }
        event
    }

    fn csi(&mut self, csi: &Csi<'_>) -> Option<TermEvent> {
        if self.cursor_reports > 0
            && let Some(reply) = plain_cursor_position(csi)
        {
            self.cursor_reports -= 1;
            return Some(reply_event(reply));
        }
        let params = csi.params;
        match (csi.private, csi.intermediates, csi.final_byte) {
            (None, [], b'u') => kitty_key(csi).map(TermEvent::Key),
            (None, [], b'~') => tilde_key(csi).map(TermEvent::Key),
            (None, [], b'I') if params.is_empty() => Some(TermEvent::Focus(true)),
            (None, [], b'O') if params.is_empty() => Some(TermEvent::Focus(false)),
            (None, [], b'Z') => {
                let (modifiers, kind) = letter_modifiers(csi)?;
                let key = KeyEvent::press(Key::Tab, modifiers | Modifiers::SHIFT);
                Some(TermEvent::Key(KeyEvent { kind, ..key }))
            }
            (None, [], final_byte @ (b'A'..=b'H' | b'P'..=b'S')) => {
                let key = letter_key(final_byte)?;
                let (modifiers, kind) = letter_modifiers(csi)?;
                Some(TermEvent::Key(KeyEvent {
                    kind,
                    ..KeyEvent::press(key, modifiers)
                }))
            }
            (Some(b'<'), [], b'M' | b'm') => self.mouse(csi).map(TermEvent::Mouse),
            _ => Reply::parse(&Token::Csi(*csi)).map(reply_event),
        }
    }

    fn mouse(&self, csi: &Csi<'_>) -> Option<MouseEvent> {
        let params = csi.params;
        if params.len() != 3 {
            return None;
        }
        let code = params.value(0)?;
        let x = params.get(1)?.signed()?;
        let y = params.get(2)?.signed()?;
        let mut modifiers = Modifiers::NONE;
        for (bit, modifier) in [
            (4, Modifiers::SHIFT),
            (8, Modifiers::ALT),
            (16, Modifiers::CTRL),
        ] {
            if code & bit != 0 {
                modifiers |= modifier;
            }
        }
        let motion = code & 32 != 0;
        let button_code = code & !(4 | 8 | 16 | 32);
        let release = csi.final_byte == b'm';
        let kind = if (64..=67).contains(&button_code) {
            // A scroll step is a press without motion.
            if release || motion {
                return None;
            }
            MouseKind::Scroll(match button_code {
                64 => ScrollDirection::Up,
                65 => ScrollDirection::Down,
                66 => ScrollDirection::Left,
                _ => ScrollDirection::Right,
            })
        } else {
            let button = match button_code {
                0 => Some(MouseButton::Left),
                1 => Some(MouseButton::Middle),
                2 => Some(MouseButton::Right),
                3 => None,
                128 => Some(MouseButton::Back),
                129 => Some(MouseButton::Forward),
                130..=131 => Some(MouseButton::Other(u8::try_from(button_code - 120).ok()?)),
                _ => return None,
            };
            match (motion, release) {
                (true, _) => MouseKind::Move(button),
                (false, true) => MouseKind::Release(button?),
                (false, false) => MouseKind::Press(button?),
            }
        };
        let position = if self.pixel_mouse {
            let (x, y) = match self.mouse_point_scale {
                Some(scale) => (point_pixels(x, scale)?, point_pixels(y, scale)?),
                None => (x, y),
            };
            MousePosition::Pixel { x, y }
        } else {
            // Cells count from one.
            let col = u16::try_from(x.checked_sub(1)?).ok()?;
            let row = u16::try_from(y.checked_sub(1)?).ok()?;
            MousePosition::Cell { col, row }
        };
        Some(MouseEvent {
            kind,
            modifiers,
            position,
        })
    }

    /// Collects the text of a bracketed paste until `CSI 201 ~`.
    fn paste_token(&mut self, token: Token<'_>, emit: &mut impl FnMut(TermEvent)) {
        let Some(paste) = self.paste.as_mut() else {
            return;
        };
        let after_cr = std::mem::replace(&mut paste.after_cr, token == Token::Control(b'\r'));
        let c = match token {
            Token::Csi(csi) if is_paste_marker(&csi, b"201") => {
                if let Some(paste) = self.paste.take() {
                    emit(TermEvent::Paste(paste.text));
                }
                return;
            }
            Token::Char(c) => c,
            // Line breaks arrive as CR, LF or both; each becomes one '\n'.
            Token::Control(b'\n') if after_cr => return,
            Token::Control(b'\r' | b'\n') => '\n',
            Token::Control(b'\t') => '\t',
            // Other controls and sequences inside a paste are dropped.
            _ => return,
        };
        if paste.text.len() + c.len_utf8() > self.paste_limit {
            if !paste.truncated {
                paste.truncated = true;
                self.truncated_pastes += 1;
            }
            return;
        }
        paste.text.push(c);
    }
}

/// Whether `csi` is `CSI 200 ~`, which starts a bracketed paste, or `CSI 201 ~`, which ends
/// it, as `number` says.
fn is_paste_marker(csi: &Csi<'_>, number: &[u8]) -> bool {
    csi.final_byte == b'~'
        && csi.private.is_none()
        && csi.intermediates.is_empty()
        && csi.params.as_bytes() == number
}

/// The event for a reply: resizes, color schemes and visibility have events of their own.
fn reply_event(reply: Reply) -> TermEvent {
    match reply {
        Reply::Resize(report) => TermEvent::Resize(WindowSize::new(
            GridSize::new(saturate(report.cols), saturate(report.rows)),
            PixelSize::new(report.width_px, report.height_px),
        )),
        Reply::ColorScheme(Scheme::Dark) => TermEvent::ColorScheme(ColorScheme::Dark),
        Reply::ColorScheme(Scheme::Light) => TermEvent::ColorScheme(ColorScheme::Light),
        Reply::Visibility(visible) => TermEvent::Visible(visible),
        other => TermEvent::Reply(other),
    }
}

fn saturate(value: u32) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

/// Converts a one-based `point` to a zero-based device pixel (`scale` is in hundredths).
fn point_pixels(point: i32, scale: u32) -> Option<i32> {
    let pixels = (i64::from(point) - 1).checked_mul(i64::from(scale))? / 100;
    i32::try_from(pixels).ok()
}

/// A key from a character in the legacy encoding: an upper-case ASCII letter is Shift and the
/// letter.
fn legacy_char(c: char) -> KeyEvent {
    let event = if c.is_ascii_uppercase() {
        KeyEvent::press(Key::Char(c.to_ascii_lowercase()), Modifiers::SHIFT)
    } else {
        KeyEvent::press(Key::Char(c), Modifiers::NONE)
    };
    event.with_text(c)
}

/// `key` with Alt held, as the legacy encoding writes it, `ESC` and the key: a shortcut, which
/// types no text, as the kitty keyboard protocol reports it.
fn with_alt(mut key: KeyEvent) -> KeyEvent {
    key.modifiers |= Modifiers::ALT;
    key.text = None;
    key
}

/// A key from a control character in the legacy encoding, as terminals map Ctrl
/// combinations to them (the kitty keyboard protocol's table of legacy Ctrl mappings).
fn legacy_control(byte: u8) -> Option<KeyEvent> {
    let (key, modifiers) = match byte {
        b'\r' => (Key::Enter, Modifiers::NONE),
        b'\t' => (Key::Tab, Modifiers::NONE),
        0x7f => (Key::Backspace, Modifiers::NONE),
        // Ctrl+Backspace in most terminals, and also Ctrl+H.
        0x08 => (Key::Backspace, Modifiers::CTRL),
        0x00 => (Key::Char(' '), Modifiers::CTRL),
        0x01..=0x1a => (Key::Char(char::from(b'a' + byte - 1)), Modifiers::CTRL),
        // Ctrl+4 to Ctrl+7 on a US keyboard, which are also Ctrl+\ ] ^ _.
        0x1c..=0x1f => (Key::Char(char::from(b'4' + byte - 0x1c)), Modifiers::CTRL),
        _ => return None,
    };
    Some(KeyEvent::press(key, modifiers))
}

/// The key of a `CSI 1 ; … letter` or `SS3 letter` sequence.
fn letter_key(byte: u8) -> Option<Key> {
    Some(match byte {
        b'A' => Key::Up,
        b'B' => Key::Down,
        b'C' => Key::Right,
        b'D' => Key::Left,
        b'E' => Key::Keypad(KeypadKey::Begin),
        b'F' => Key::End,
        b'H' => Key::Home,
        b'P' => Key::F(1),
        b'Q' => Key::F(2),
        // F3 in legacy encodings; the kitty protocol uses `CSI 13 ~`.
        b'R' => Key::F(3),
        b'S' => Key::F(4),
        _ => return None,
    })
}

/// The modifiers and event type of a `CSI 1 ; modifiers[:event] letter` sequence; the first
/// parameter, if present, must be 1.
fn letter_modifiers(csi: &Csi<'_>) -> Option<(Modifiers, KeyKind)> {
    let params = csi.params;
    match params.len() {
        0 => Some((Modifiers::NONE, KeyKind::Press)),
        1 | 2 => {
            let first = params.get(0)?;
            if !first.is_empty() && first.value()? != 1 {
                return None;
            }
            modifiers_and_kind(params.get(1))
        }
        _ => None,
    }
}

/// The key of a `CSI number ; modifiers[:event] ~` sequence.
fn tilde_key(csi: &Csi<'_>) -> Option<KeyEvent> {
    let params = csi.params;
    if params.len() > 2 {
        return None;
    }
    let key = match params.value(0)? {
        2 => Key::Insert,
        3 => Key::Delete,
        5 => Key::PageUp,
        6 => Key::PageDown,
        7 => Key::Home,
        8 => Key::End,
        11 => Key::F(1),
        12 => Key::F(2),
        13 => Key::F(3),
        14 => Key::F(4),
        15 => Key::F(5),
        17 => Key::F(6),
        18 => Key::F(7),
        19 => Key::F(8),
        20 => Key::F(9),
        21 => Key::F(10),
        23 => Key::F(11),
        24 => Key::F(12),
        29 => Key::Menu,
        57427 => Key::Keypad(KeypadKey::Begin),
        _ => return None,
    };
    let (modifiers, kind) = modifiers_and_kind(params.get(1))?;
    Some(KeyEvent {
        kind,
        ..KeyEvent::press(key, modifiers)
    })
}

/// The key of a kitty keyboard protocol report:
/// `CSI code[:shifted[:base]] ; modifiers[:event] ; text u`.
fn kitty_key(csi: &Csi<'_>) -> Option<KeyEvent> {
    let params = csi.params;
    if params.len() > 3 {
        return None;
    }
    let key_field = params.get(0)?;
    let key = Key::from_kitty_code(key_field.value()?)?;
    let alternate = |index| {
        key_field
            .subparam(index)
            .and_then(char::from_u32)
            .filter(|c| !c.is_control())
    };
    let (modifiers, kind) = modifiers_and_kind(params.get(1))?;
    let text = match params.get(2) {
        Some(field) => {
            let mut text = String::new();
            for code in field.subparams().take(MAX_KEY_TEXT) {
                let c = decimal(code)
                    .and_then(char::from_u32)
                    .filter(|c| !c.is_control())?;
                text.push(c);
            }
            (!text.is_empty()).then_some(text)
        }
        None => None,
    };
    Some(KeyEvent {
        key,
        modifiers,
        kind,
        text,
        shifted: alternate(1),
        base: alternate(2),
    })
}

/// Decodes the field `modifiers[:event]`: the modifiers, `1 + bits`, and the event type, 1
/// press, 2 repeat, 3 release. A missing field or value is the default.
fn modifiers_and_kind(field: Option<Param<'_>>) -> Option<(Modifiers, KeyKind)> {
    let modifiers = field.and_then(|field| field.value());
    let kind = field.and_then(|field| field.subparam(1));
    let bits = u8::try_from(modifiers.unwrap_or(1).checked_sub(1)?).ok()?;
    let kind = match kind.unwrap_or(1) {
        1 => KeyKind::Press,
        2 => KeyKind::Repeat,
        3 => KeyKind::Release,
        _ => return None,
    };
    Some((Modifiers::from_bits(bits), kind))
}

#[cfg(test)]
mod tests;
