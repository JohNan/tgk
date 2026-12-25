//! Builders for non-graphics terminal control sequences (modes, queries, cursor, OSC, and tmux framing).
//!
//! Each helper appends directly to a caller-owned buffer. Coordinates are zero-based (converting
//! to 1-based on the wire where required, such as in [`cursor_to`]). String sequences terminate
//! with `ST` (`ESC \`), and user-supplied strings are encoded or sanitized so they cannot break
//! out of their sequence.
//!
//! ```
//! use tgk_protocol::sequence::{self, DecMode};
//!
//! let mut out = Vec::new();
//! sequence::begin_synchronized_update(&mut out);
//! sequence::cursor_to(&mut out, 0, 4);
//! sequence::reset_mode(&mut out, DecMode::CURSOR_VISIBLE);
//! sequence::end_synchronized_update(&mut out);
//! assert_eq!(out, b"\x1b[?2026h\x1b[5;1H\x1b[?25l\x1b[?2026l");
//! ```

use std::fmt;
use std::ops::BitOr;

use crate::base64;
use crate::encode::push_decimal;
use crate::scan;

/// A DEC private mode identifier, used with [`set_mode`], [`reset_mode`], and [`query_mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DecMode(u16);

impl DecMode {
    /// Wrap text at the right margin (mode 7).
    pub const AUTOWRAP: Self = Self(7);
    /// Show the terminal cursor (mode 25).
    pub const CURSOR_VISIBLE: Self = Self(25);
    /// Report mouse button presses and releases (mode 1000).
    pub const MOUSE_PRESSES: Self = Self(1000);
    /// Report mouse presses, releases, and drags (mode 1002).
    pub const MOUSE_DRAGS: Self = Self(1002);
    /// Report all mouse motion events (mode 1003).
    pub const MOUSE_MOTION: Self = Self(1003);
    /// Report focus in/out (`CSI I` / `CSI O`, mode 1004).
    pub const FOCUS_REPORTS: Self = Self(1004);
    /// SGR mouse reporting (`CSI < b ; x ; y M`, mode 1006).
    pub const MOUSE_SGR: Self = Self(1006);
    /// SGR mouse reporting in device pixels (mode 1016).
    pub const MOUSE_SGR_PIXELS: Self = Self(1016);
    /// Alternate screen buffer with saved cursor (mode 1049).
    pub const ALTERNATE_SCREEN: Self = Self(1049);
    /// Bracketed paste (`CSI 200 ~ … CSI 201 ~`, mode 2004).
    pub const BRACKETED_PASTE: Self = Self(2004);
    /// Synchronized output updates (mode 2026).
    pub const SYNCHRONIZED_OUTPUT: Self = Self(2026);
    /// Terminal light/dark color-scheme change notifications (mode 2031).
    pub const COLOR_SCHEME_REPORTS: Self = Self(2031);
    /// Window visibility notifications (mode 2033).
    pub const VISIBILITY_REPORTS: Self = Self(2033);
    /// In-band terminal resize notifications (mode 2048).
    pub const IN_BAND_RESIZE: Self = Self(2048);

    /// Wraps a raw DEC private mode number.
    #[must_use]
    pub const fn new(number: u16) -> Self {
        Self(number)
    }

    /// Returns the numeric mode id.
    #[must_use]
    pub const fn number(self) -> u16 {
        self.0
    }
}

impl fmt::Display for DecMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Kitty keyboard protocol enhancement flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct KeyboardFlags(u8);

impl KeyboardFlags {
    /// No enhancements (legacy terminal key encoding).
    pub const NONE: Self = Self(0);
    /// Disambiguate Escape and Alt/Ctrl combinations via `CSI u` (bit 1).
    pub const DISAMBIGUATE: Self = Self(1);
    /// Report key repeat and release events (bit 2).
    pub const REPORT_EVENTS: Self = Self(2);
    /// Report shifted and base-layout alternate keys (bit 4).
    pub const REPORT_ALTERNATES: Self = Self(4);
    /// Report all keys (including text keys) as escape sequences (bit 8).
    pub const REPORT_ALL_KEYS: Self = Self(8);
    /// Include generated text alongside key events (bit 16).
    pub const REPORT_TEXT: Self = Self(16);
    /// All defined keyboard enhancement flags.
    pub const ALL: Self = Self(0x1f);

    /// Creates flags from raw bits, ignoring undefined bits above bit 4.
    #[must_use]
    pub const fn from_bits(bits: u32) -> Self {
        Self((bits & 0x1f).to_le_bytes()[0])
    }

    /// Returns the raw flag bitmask.
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Returns `true` if all bits in `other` are set.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Returns the bitwise OR of `self` and `other` (const-compatible).
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl BitOr for KeyboardFlags {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

fn csi(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[");
}

fn st(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b\\");
}

/// Moves the cursor to zero-based `col` and `row` (CUP, `CSI row ; col H`).
pub fn cursor_to(out: &mut Vec<u8>, col: u16, row: u16) {
    csi(out);
    push_decimal(out, u64::from(row) + 1);
    out.push(b';');
    push_decimal(out, u64::from(col) + 1);
    out.push(b'H');
}

/// Sets a DEC private mode (DECSET, `CSI ? mode h`).
pub fn set_mode(out: &mut Vec<u8>, mode: DecMode) {
    dec_mode(out, mode, b'h');
}

/// Resets a DEC private mode (DECRST, `CSI ? mode l`).
pub fn reset_mode(out: &mut Vec<u8>, mode: DecMode) {
    dec_mode(out, mode, b'l');
}

/// Queries the state of a DEC private mode (`DECRQM`, `CSI ? mode $ p`).
///
/// The terminal responds with [`Reply::Mode`](crate::reply::Reply::Mode).
pub fn query_mode(out: &mut Vec<u8>, mode: DecMode) {
    csi(out);
    out.push(b'?');
    push_decimal(out, u64::from(mode.0));
    out.extend_from_slice(b"$p");
}

fn dec_mode(out: &mut Vec<u8>, mode: DecMode, final_byte: u8) {
    csi(out);
    out.push(b'?');
    push_decimal(out, u64::from(mode.0));
    out.push(final_byte);
}

/// Begins a synchronized update (`CSI ? 2026 h`), deferring terminal repaints until
/// [`end_synchronized_update`] or the terminal's safety timeout.
pub fn begin_synchronized_update(out: &mut Vec<u8>) {
    set_mode(out, DecMode::SYNCHRONIZED_OUTPUT);
}

/// Ends a synchronized update (`CSI ? 2026 l`).
pub fn end_synchronized_update(out: &mut Vec<u8>) {
    reset_mode(out, DecMode::SYNCHRONIZED_OUTPUT);
}

/// Sets the mouse pointer shape (`OSC 22 ; name ST`) using a CSS cursor name (such as `pointer`
/// or `not-allowed`) or an X11 cursor name (such as `hand2` or `X_cursor`).
pub fn pointer_shape(out: &mut Vec<u8>, name: &str) {
    debug_assert!(
        name.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "{name:?} is not a valid cursor name"
    );
    out.extend_from_slice(b"\x1b]22;");
    out.extend_from_slice(name.as_bytes());
    st(out);
}

/// Bitflags of SGR text attributes for [`set_rendition`], combinable with `|`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct TextAttributes(u8);

impl TextAttributes {
    /// Plain text with no attributes set.
    pub const NONE: Self = Self(0);
    /// Bold or increased intensity (`SGR 1`).
    pub const BOLD: Self = Self(1);
    /// Faint or decreased intensity (`SGR 2`).
    pub const DIM: Self = Self(2);
    /// Italic (`SGR 3`).
    pub const ITALIC: Self = Self(4);
    /// Single underline (`SGR 4`).
    pub const UNDERLINE: Self = Self(8);
    /// Reverse video: swaps foreground and background colors (`SGR 7`).
    pub const REVERSE: Self = Self(16);
    /// Crossed out (`SGR 9`).
    pub const STRIKETHROUGH: Self = Self(32);

    /// SGR parameter codes for each attribute, in emission order.
    const CODES: [(Self, &'static [u8]); 6] = [
        (Self::BOLD, b";1"),
        (Self::DIM, b";2"),
        (Self::ITALIC, b";3"),
        (Self::UNDERLINE, b";4"),
        (Self::REVERSE, b";7"),
        (Self::STRIKETHROUGH, b";9"),
    ];

    /// Returns `true` if all attributes in `other` are set.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Combines the attributes of `self` and `other` (usable in `const` contexts).
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl BitOr for TextAttributes {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        self.union(other)
    }
}

/// Sets SGR text attributes starting from a reset (`SGR 0`), enabling `attributes` and optional
/// 24-bit RGB foreground and background colors.
pub fn set_rendition(
    out: &mut Vec<u8>,
    attributes: TextAttributes,
    foreground: Option<[u8; 3]>,
    background: Option<[u8; 3]>,
) {
    out.extend_from_slice(b"\x1b[0");
    for (attribute, code) in TextAttributes::CODES {
        if attributes.contains(attribute) {
            out.extend_from_slice(code);
        }
    }
    for (selector, color) in [(b"38", foreground), (b"48", background)] {
        if let Some(color) = color {
            out.push(b';');
            out.extend_from_slice(selector);
            out.extend_from_slice(b";2");
            for channel in color {
                out.push(b';');
                push_decimal(out, u64::from(channel));
            }
        }
    }
    out.push(b'm');
}

/// Resets all SGR text attributes back to terminal defaults (`SGR 0`).
pub fn reset_rendition(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[0m");
}

/// Resets the mouse pointer shape back to the terminal default (`OSC 22 ; ST`).
pub fn reset_pointer_shape(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b]22;");
    st(out);
}

/// Copies `text` to the system clipboard (`OSC 52 ; c ; base64 ST`).
pub fn copy_to_clipboard(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(b"\x1b]52;c;");
    base64::encode(text.as_bytes(), out);
    st(out);
}

/// Starts an OSC 8 hyperlink to `uri` (`OSC 8 ; id=… ; uri ST`), closed by [`end_hyperlink`].
///
/// Separate text runs sharing an `id` highlight together on hover. Non-printable ASCII bytes in
/// `uri` are percent-encoded, and an `id` containing characters outside ASCII alphanumerics, `-`,
/// `_`, and `.` is omitted.
pub fn start_hyperlink(out: &mut Vec<u8>, uri: &str, id: Option<&str>) {
    out.extend_from_slice(b"\x1b]8;");
    if let Some(id) = id.filter(|id| {
        !id.is_empty()
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    }) {
        out.extend_from_slice(b"id=");
        out.extend_from_slice(id.as_bytes());
    }
    out.push(b';');
    for byte in uri.bytes() {
        if (0x21..0x7f).contains(&byte) {
            out.push(byte);
        } else {
            out.push(b'%');
            out.push(HEX_DIGITS[usize::from(byte >> 4)]);
            out.push(HEX_DIGITS[usize::from(byte & 0xf)]);
        }
    }
    st(out);
}

const HEX_DIGITS: &[u8; 16] = b"0123456789ABCDEF";

/// Ends a hyperlink (`OSC 8 ; ; ST`).
pub fn end_hyperlink(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b]8;;");
    st(out);
}

/// Queries the default foreground color (`OSC 10 ; ? ST`).
pub fn query_foreground(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b]10;?");
    st(out);
}

/// Queries the default background color (`OSC 11 ; ? ST`).
pub fn query_background(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b]11;?");
    st(out);
}

/// Queries the text-area dimensions in device pixels (`CSI 14 t`).
pub fn query_text_area_pixels(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[14t");
}

/// Queries the cell dimensions in device pixels (`CSI 16 t`).
pub fn query_cell_pixels(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[16t");
}

/// Queries iTerm2's cell size in points and display scale (`OSC 1337 ; ReportCellSize ST`).
pub fn query_cell_points(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b]1337;ReportCellSize");
    st(out);
}

/// Queries the text-area dimensions in cells (`CSI 18 t`).
pub fn query_text_area_cells(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[18t");
}

/// Queries the terminal's name and version (`XTVERSION`, `CSI > q`).
pub fn query_version(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[>q");
}

/// Queries primary device attributes (`DA1`, `CSI c`).
///
/// Every terminal replies to DA1 in order, making it a reliable fence at the end of a probe batch.
pub fn query_device_attributes(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[c");
}

/// Queries the cursor position (`DECXCPR`, `CSI ? 6 n`), whose reply is unambiguous with key events.
pub fn query_cursor_position(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[?6n");
}

/// Queries the cursor position using standard `CPR` (`CSI 6 n`).
///
/// Supported universally, though its reply (`CSI row ; col R`) collides with legacy modified F3 keys.
pub fn query_plain_cursor_position(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[6n");
}

/// Queries the terminal's dark/light color scheme (`CSI ? 996 n`).
pub fn query_color_scheme(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[?996n");
}

/// Queries whether the terminal window is visible (`CSI ? 998 n`).
pub fn query_visibility(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[?998n");
}

/// Queries device operating status (`DSR`, `CSI 5 n`); terminals reply with `CSI 0 n`.
pub fn query_operating_status(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[5n");
}

/// Pushes keyboard enhancement flags onto the terminal's stack (`CSI > flags u`).
pub fn push_keyboard_flags(out: &mut Vec<u8>, flags: KeyboardFlags) {
    csi(out);
    out.push(b'>');
    push_decimal(out, u64::from(flags.0));
    out.push(b'u');
}

/// Pops `count` entries from the terminal's keyboard flag stack (`CSI < count u`).
pub fn pop_keyboard_flags(out: &mut Vec<u8>, count: u16) {
    csi(out);
    out.push(b'<');
    if count != 1 {
        push_decimal(out, u64::from(count));
    }
    out.push(b'u');
}

/// Queries the active keyboard enhancement flags (`CSI ? u`).
pub fn query_keyboard_flags(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[?u");
}

/// Controls whether escape sequences are emitted directly or wrapped for tmux passthrough.
///
/// ```
/// use tgk_protocol::sequence::{self, Framing};
///
/// let mut out = Vec::new();
/// Framing::Tmux.write(&mut out, sequence::query_device_attributes);
/// assert_eq!(out, b"\x1bPtmux;\x1b\x1b[c\x1b\\");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Framing {
    /// Emit sequences directly to the terminal.
    #[default]
    Direct,
    /// Wrap each sequence in `DCS tmux ; … ST` with inner `ESC` bytes doubled.
    ///
    /// tmux forwards wrapped sequences to the outer terminal when `allow-passthrough` is enabled,
    /// and silently discards them otherwise.
    Tmux,
}

const TMUX_START: &[u8] = b"\x1bPtmux;";

impl Framing {
    /// Writes a sequence produced by `write` into `out`, applying this framing.
    pub fn write(self, out: &mut Vec<u8>, write: impl FnOnce(&mut Vec<u8>)) {
        match self {
            Self::Direct => write(out),
            Self::Tmux => {
                out.extend_from_slice(TMUX_START);
                let start = out.len();
                write(out);
                double_escapes(out, start);
                st(out);
            }
        }
    }

    /// Opens a framed sequence without buffering/copying the body (used by graphics commands
    /// whose payloads never contain `ESC`).
    pub(crate) fn open(self, out: &mut Vec<u8>) {
        if self == Self::Tmux {
            out.extend_from_slice(TMUX_START);
        }
    }

    pub(crate) fn escape(self, out: &mut Vec<u8>) {
        out.push(0x1b);
        if self == Self::Tmux {
            out.push(0x1b);
        }
    }

    pub(crate) fn close(self, out: &mut Vec<u8>) {
        if self == Self::Tmux {
            st(out);
        }
    }
}

/// Doubles every `ESC` byte in `out[start..]` in place.
fn double_escapes(out: &mut Vec<u8>, start: usize) {
    let mut escapes = 0;
    let mut rest = &out[start..];
    while let Some(at) = scan::find(rest, |byte| byte == 0x1b) {
        escapes += 1;
        rest = &rest[at + 1..];
    }
    if escapes == 0 {
        return;
    }
    // Shift backwards from the end so we never overwrite unread bytes.
    let old_len = out.len();
    out.resize(old_len + escapes, 0);
    let mut write = out.len();
    for read in (start..old_len).rev() {
        let byte = out[read];
        write -= 1;
        out[write] = byte;
        if byte == 0x1b {
            write -= 1;
            out[write] = byte;
        }
    }
    debug_assert_eq!(write, start);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{Parser, Token};
    use crate::reply::Reply;

    fn golden(write: impl FnOnce(&mut Vec<u8>)) -> String {
        let mut out = Vec::new();
        write(&mut out);
        String::from_utf8(out).unwrap().replace('\x1b', "⎋")
    }

    #[test]
    fn cursor_and_modes() {
        assert_eq!(golden(|out| cursor_to(out, 0, 0)), "⎋[1;1H");
        assert_eq!(golden(|out| cursor_to(out, 79, 23)), "⎋[24;80H");
        assert_eq!(
            golden(|out| cursor_to(out, u16::MAX, u16::MAX)),
            "⎋[65536;65536H"
        );
        for (mode, number) in [
            (DecMode::CURSOR_VISIBLE, 25),
            (DecMode::MOUSE_PRESSES, 1000),
            (DecMode::MOUSE_DRAGS, 1002),
            (DecMode::MOUSE_MOTION, 1003),
            (DecMode::FOCUS_REPORTS, 1004),
            (DecMode::MOUSE_SGR, 1006),
            (DecMode::MOUSE_SGR_PIXELS, 1016),
            (DecMode::ALTERNATE_SCREEN, 1049),
            (DecMode::BRACKETED_PASTE, 2004),
            (DecMode::SYNCHRONIZED_OUTPUT, 2026),
            (DecMode::COLOR_SCHEME_REPORTS, 2031),
            (DecMode::VISIBILITY_REPORTS, 2033),
            (DecMode::IN_BAND_RESIZE, 2048),
        ] {
            assert_eq!(mode.number(), number);
            assert_eq!(golden(|out| set_mode(out, mode)), format!("⎋[?{number}h"));
            assert_eq!(golden(|out| reset_mode(out, mode)), format!("⎋[?{number}l"));
            assert_eq!(
                golden(|out| query_mode(out, mode)),
                format!("⎋[?{number}$p")
            );
        }
        assert_eq!(DecMode::new(7).to_string(), "7");
        assert_eq!(golden(begin_synchronized_update), "⎋[?2026h");
        assert_eq!(golden(end_synchronized_update), "⎋[?2026l");
    }

    #[test]
    fn queries() {
        assert_eq!(golden(query_foreground), "⎋]10;?⎋\\");
        assert_eq!(golden(query_background), "⎋]11;?⎋\\");
        assert_eq!(golden(query_text_area_pixels), "⎋[14t");
        assert_eq!(golden(query_cell_pixels), "⎋[16t");
        assert_eq!(golden(query_cell_points), "⎋]1337;ReportCellSize⎋\\");
        assert_eq!(golden(query_text_area_cells), "⎋[18t");
        assert_eq!(golden(query_version), "⎋[>q");
        assert_eq!(golden(query_device_attributes), "⎋[c");
        assert_eq!(golden(query_cursor_position), "⎋[?6n");
        assert_eq!(golden(query_plain_cursor_position), "⎋[6n");
        assert_eq!(golden(query_color_scheme), "⎋[?996n");
        assert_eq!(golden(query_visibility), "⎋[?998n");
        assert_eq!(golden(query_operating_status), "⎋[5n");
        assert_eq!(golden(query_keyboard_flags), "⎋[?u");
    }

    #[test]
    fn keyboard_flags() {
        let tgk = KeyboardFlags::DISAMBIGUATE
            | KeyboardFlags::REPORT_EVENTS
            | KeyboardFlags::REPORT_ALL_KEYS
            | KeyboardFlags::REPORT_TEXT;
        assert_eq!(tgk.bits(), 27);
        assert_eq!(
            KeyboardFlags::DISAMBIGUATE.union(KeyboardFlags::REPORT_TEXT),
            KeyboardFlags::from_bits(17)
        );
        assert!(tgk.contains(KeyboardFlags::REPORT_EVENTS));
        assert!(!tgk.contains(KeyboardFlags::REPORT_ALTERNATES));
        assert_eq!(KeyboardFlags::from_bits(0xff).bits(), 31);
        assert_eq!(golden(|out| push_keyboard_flags(out, tgk)), "⎋[>27u");
        assert_eq!(
            golden(|out| push_keyboard_flags(out, KeyboardFlags::NONE)),
            "⎋[>0u"
        );
        assert_eq!(golden(|out| pop_keyboard_flags(out, 1)), "⎋[<u");
        assert_eq!(golden(|out| pop_keyboard_flags(out, 3)), "⎋[<3u");
    }

    #[test]
    fn pointer_shapes() {
        assert_eq!(
            golden(|out| pointer_shape(out, "not-allowed")),
            "⎋]22;not-allowed⎋\\"
        );
        assert_eq!(
            golden(|out| pointer_shape(out, "X_cursor")),
            "⎋]22;X_cursor⎋\\"
        );
        assert_eq!(golden(reset_pointer_shape), "⎋]22;⎋\\");
    }

    #[test]
    fn renditions() {
        let bold_reverse = TextAttributes::BOLD | TextAttributes::REVERSE;
        assert_eq!(
            golden(|out| set_rendition(out, bold_reverse, Some([1, 2, 3]), Some([40, 50, 255]))),
            "⎋[0;1;7;38;2;1;2;3;48;2;40;50;255m"
        );
        assert_eq!(
            golden(|out| set_rendition(out, TextAttributes::NONE, None, Some([0, 0, 0]))),
            "⎋[0;48;2;0;0;0m"
        );
        let every = [
            TextAttributes::BOLD,
            TextAttributes::DIM,
            TextAttributes::ITALIC,
            TextAttributes::UNDERLINE,
            TextAttributes::REVERSE,
            TextAttributes::STRIKETHROUGH,
        ]
        .into_iter()
        .fold(TextAttributes::NONE, TextAttributes::union);
        assert_eq!(
            golden(|out| set_rendition(out, every, None, None)),
            "⎋[0;1;2;3;4;7;9m"
        );
        assert!(every.contains(bold_reverse) && !bold_reverse.contains(every));
        assert_eq!(golden(reset_rendition), "⎋[0m");
    }

    #[test]
    fn clipboard_and_hyperlinks() {
        assert_eq!(
            golden(|out| copy_to_clipboard(out, "tgk")),
            "⎋]52;c;dGdr⎋\\"
        );
        assert_eq!(golden(|out| copy_to_clipboard(out, "")), "⎋]52;c;⎋\\");
        assert_eq!(
            golden(|out| start_hyperlink(out, "https://example.com/a;b", None)),
            "⎋]8;;https://example.com/a;b⎋\\"
        );
        assert_eq!(
            golden(|out| start_hyperlink(out, "https://x/ä b\x1b\\", Some("link-1"))),
            "⎋]8;id=link-1;https://x/%C3%A4%20b%1B\\⎋\\"
        );
        assert_eq!(
            golden(|out| start_hyperlink(out, "file:///f", Some("bad;id"))),
            "⎋]8;;file:///f⎋\\"
        );
        assert_eq!(golden(end_hyperlink), "⎋]8;;⎋\\");
    }

    #[test]
    fn hyperlinks_cannot_escape_their_sequence() {
        let mut out = Vec::new();
        start_hyperlink(&mut out, "x\x1b]52;c;ZXZpbA==\x07\x1b\\y", Some("\x1b"));
        let mut tokens = 0;
        Parser::new().advance(&out, |token| {
            tokens += 1;
            assert!(matches!(token, Token::Osc(_)), "{token:?}");
        });
        assert_eq!(tokens, 1);
    }

    #[test]
    fn tmux_framing_doubles_escapes() {
        assert_eq!(
            golden(|out| Framing::Tmux.write(out, |out| out.extend_from_slice(b"\x1b_Ga=d\x1b\\"))),
            "⎋Ptmux;⎋⎋_Ga=d⎋⎋\\⎋\\"
        );
        assert_eq!(
            golden(|out| Framing::Tmux.write(out, |out| copy_to_clipboard(out, "tgk"))),
            "⎋Ptmux;⎋⎋]52;c;dGdr⎋⎋\\⎋\\"
        );
        assert_eq!(golden(|out| Framing::Tmux.write(out, |_| {})), "⎋Ptmux;⎋\\");
        assert_eq!(
            golden(|out| Framing::Direct.write(out, query_device_attributes)),
            "⎋[c"
        );
        // What was in the buffer before stays as it was.
        let mut out = b"\x1b[0m".to_vec();
        Framing::Tmux.write(&mut out, query_version);
        assert_eq!(out, b"\x1b[0m\x1bPtmux;\x1b\x1b[>q\x1b\\");
        // The tokenizer recovers the wrapped sequence, however many escapes it holds.
        for sequence in [&b"\x1b[>q"[..], b"x", b"\x1b\x1b\x1b", &[0x1b; 100]] {
            let mut out = Vec::new();
            Framing::Tmux.write(&mut out, |out| out.extend_from_slice(sequence));
            let mut tokens = 0;
            Parser::new().advance(&out, |token| match token {
                Token::Dcs(dcs) => {
                    tokens += 1;
                    assert_eq!(dcs.final_byte, b't');
                    assert_eq!(dcs.data, [b"mux;", sequence].concat());
                }
                other => panic!("{other:?}"),
            });
            assert_eq!(tokens, 1);
        }
    }

    #[test]
    fn queries_and_replies_agree_with_the_parser() {
        // Every query is a single well-formed token.
        let queries: [fn(&mut Vec<u8>); 13] = [
            query_foreground,
            query_background,
            query_text_area_pixels,
            query_cell_pixels,
            query_text_area_cells,
            query_version,
            query_device_attributes,
            query_cursor_position,
            query_plain_cursor_position,
            query_color_scheme,
            query_visibility,
            query_operating_status,
            query_keyboard_flags,
        ];
        for query in queries {
            let mut out = Vec::new();
            query(&mut out);
            let mut count = 0;
            let mut parser = Parser::new();
            parser.advance(&out, |token| {
                count += 1;
                // A query is never mistaken for a reply.
                assert_eq!(Reply::parse(&token), None, "{token:?}");
            });
            assert_eq!((count, parser.stats().malformed), (1, 0), "{out:?}");
        }
    }
}
