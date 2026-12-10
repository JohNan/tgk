//! Streaming tokenizer for terminal byte streams.
//!
//! [`Parser`] splits raw terminal bytes into text, control characters, and escape sequences (CSI,
//! OSC, DCS, APC, SS3, and plain ESC sequences). It implements Paul Williams's DEC VT500 state
//! machine extended with UTF-8 text decoding and string-body capture for APC, OSC, and DCS
//! payloads (used by terminal replies and graphics commands).
//!
//! The same parser handles both directions of a terminal session: incoming replies/input from the
//! terminal, and outgoing escape sequences written by a program. It performs tokenization only;
//! higher-level parsers interpret the resulting tokens.
//!
//! Because input is untrusted, the parser never panics and bounds all internal buffers using
//! [`Limits`]. Malformed, canceled, or oversized sequences are dropped and counted in [`Stats`].
//!
//! Two deliberate extensions support real-world terminal input:
//!
//! - An `ESC` that does not start a valid sequence (followed by another `ESC`, a control byte,
//!   `DEL`, or a non-ASCII byte) is emitted as [`Token::Control`]`(0x1b)` so legacy Escape and
//!   Alt key combinations (like Alt+Enter = `ESC CR`) are preserved. After an input timeout,
//!   [`Parser::flush_escape`] resolves short incomplete sequences back into their typed keys.
//! - Parameters may begin with `-`, because Ghostty reports mouse coordinates over window padding
//!   as negative SGR-Pixels values.
//!
//! When created via [`Parser::for_input`], the parser also treats `ESC` followed by `0x20..=0x2f`
//! (space through `/`) as an immediate Alt+key pair, since terminals never send ESC-intermediate
//! sequences as input.
//!
//! Inside DCS bodies, `ESC ESC` is unescaped to a single `ESC` to support tmux passthrough.

use std::fmt;

use crate::scan;

/// Maximum length of an incomplete escape sequence eligible for [`Parser::flush_escape`].
/// Longer sequences are assumed to be in-flight terminal replies rather than typed keys.
const MAX_PENDING: usize = 64;

/// Buffer limits enforced by a [`Parser`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Maximum byte length of CSI or DCS parameters (including any private marker).
    pub params: usize,
    /// Maximum byte length of an OSC, DCS, or APC string body.
    pub string: usize,
}

impl Limits {
    /// Default limits: 256 bytes for parameters and 64 KiB for string bodies.
    pub const DEFAULT: Self = Self {
        params: 256,
        string: 64 * 1024,
    };
}

impl Default for Limits {
    /// Returns [`Limits::DEFAULT`].
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Counters for dropped or invalid input encountered by a [`Parser`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    /// Sequences dropped due to invalid grammar, `CAN`/`SUB` cancellation, or interruption.
    pub malformed: u64,
    /// Sequences dropped for exceeding [`Limits`].
    pub oversized: u64,
    /// Invalid UTF-8 sequences replaced with `U+FFFD`.
    pub invalid_utf8: u64,
}

/// A single token produced from a terminal byte stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Token<'a> {
    /// A decoded Unicode scalar value (invalid UTF-8 yields `U+FFFD`).
    Char(char),
    /// A C0 control byte (`0x00..=0x1f`) or `DEL` (`0x7f`).
    ///
    /// `0x1b` is emitted for an `ESC` that did not start a sequence.
    Control(u8),
    /// A plain escape sequence (`ESC`, optional intermediates, final byte).
    Esc(Esc<'a>),
    /// A CSI control sequence (`ESC [`, parameters, intermediates, final byte).
    Csi(Csi<'a>),
    /// An SS3 sequence (`ESC O` plus its final byte), used by legacy function/arrow keys.
    Ss3(u8),
    /// An OSC string sequence (`ESC ]`, body, terminator).
    Osc(Osc<'a>),
    /// A DCS string sequence (`ESC P`, header, body, `ST`).
    Dcs(Dcs<'a>),
    /// An APC string sequence (`ESC _`, body, `ST`). Kitty graphics sequences begin with `G`.
    Apc(&'a [u8]),
}

/// Payload for [`Token::Esc`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Esc<'a> {
    /// Intermediate bytes (`0x20..=0x2f`), usually empty.
    pub intermediates: &'a [u8],
    /// Final byte (`0x30..=0x7e`).
    pub final_byte: u8,
}

/// Payload for [`Token::Csi`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Csi<'a> {
    /// Optional leading private marker (`<`, `=`, `>`, or `?`).
    pub private: Option<u8>,
    /// Parsed parameter slice.
    pub params: Params<'a>,
    /// Intermediate bytes (`0x20..=0x2f`), such as `$` in `DECRPM`.
    pub intermediates: &'a [u8],
    /// Final byte (`0x40..=0x7e`).
    pub final_byte: u8,
}

/// Payload for [`Token::Osc`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Osc<'a> {
    /// String body between `ESC ]` and the terminator.
    pub data: &'a [u8],
    /// Terminator that closed the sequence (terminals mirror the query's terminator in replies).
    pub terminator: Terminator,
}

/// Terminator that ended a string escape sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Terminator {
    /// String terminator (`ESC \`).
    St,
    /// Bell (`0x07`), accepted by xterm-compatible terminals for OSC.
    Bel,
}

/// Payload for [`Token::Dcs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dcs<'a> {
    /// Optional leading private marker (`<`, `=`, `>`, or `?`).
    pub private: Option<u8>,
    /// Parsed header parameters.
    pub params: Params<'a>,
    /// Intermediate bytes (`0x20..=0x2f`).
    pub intermediates: &'a [u8],
    /// Final header byte (`0x40..=0x7e`).
    pub final_byte: u8,
    /// String body between the header and `ST`, with `ESC ESC` unescaped to `ESC`.
    pub data: &'a [u8],
}

impl<'a> Dcs<'a> {
    /// Unwraps a tmux passthrough wrapper (`DCS tmux ; … ST`), returning the inner bytes.
    ///
    /// Returns `None` for any other DCS sequence.
    #[must_use]
    pub fn tmux_passthrough(&self) -> Option<&'a [u8]> {
        let header = self.private.is_none() && self.params.is_empty();
        let tmux = header && self.intermediates.is_empty() && self.final_byte == b't';
        tmux.then(|| self.data.strip_prefix(b"mux;")).flatten()
    }
}

/// Raw `;`-separated parameters (with `:`-separated subparameters) of a CSI or DCS sequence.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub struct Params<'a> {
    raw: &'a [u8],
}

impl<'a> Params<'a> {
    /// Constructs a `Params` view from raw parameter bytes (for example `b"1;2:3"`).
    #[must_use]
    pub const fn new(raw: &'a [u8]) -> Self {
        Self { raw }
    }

    /// Returns the raw parameter bytes without any private marker.
    #[must_use]
    pub const fn as_bytes(&self) -> &'a [u8] {
        self.raw
    }

    /// Returns `true` if there are no parameter bytes.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.raw.is_empty()
    }

    /// Iterates over the `;`-separated parameters.
    ///
    /// Empty raw input yields 0 parameters; otherwise there is one parameter per `;`-delimited
    /// segment (empty segments have [`Param::is_empty`] set).
    pub fn iter(&self) -> impl Iterator<Item = Param<'a>> + use<'a> {
        let raw = self.raw;
        let parts = (!raw.is_empty()).then(|| raw.split(|&byte| byte == b';'));
        parts.into_iter().flatten().map(|raw| Param { raw })
    }

    /// Returns the number of parameters.
    #[must_use]
    pub fn len(&self) -> usize {
        self.iter().count()
    }

    /// Returns the parameter at `index`, if present.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<Param<'a>> {
        self.iter().nth(index)
    }

    /// Parses the first subparameter at `index` as an unsigned integer.
    #[must_use]
    pub fn value(&self, index: usize) -> Option<u32> {
        self.get(index)?.value()
    }
}

impl fmt::Debug for Params<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Params({:?})", String::from_utf8_lossy(self.raw))
    }
}

/// A single CSI/DCS parameter, possibly containing `:`-separated subparameters.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Param<'a> {
    raw: &'a [u8],
}

impl<'a> Param<'a> {
    /// Returns the raw bytes of this parameter.
    #[must_use]
    pub const fn as_bytes(&self) -> &'a [u8] {
        self.raw
    }

    /// Returns `true` if the parameter is empty (meaning "use default").
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.raw.is_empty()
    }

    /// Iterates over the `:`-separated subparameters (yields one item if there is no `:`).
    pub fn subparams(&self) -> impl Iterator<Item = &'a [u8]> + use<'a> {
        self.raw.split(|&byte| byte == b':')
    }

    /// Parses the first subparameter as a `u32`, returning `None` if empty, invalid, or out of range.
    #[must_use]
    pub fn value(&self) -> Option<u32> {
        decimal(self.subparams().next()?)
    }

    /// Parses the first subparameter as an `i32`, returning `None` if empty, invalid, or out of range.
    #[must_use]
    pub fn signed(&self) -> Option<i32> {
        signed(self.subparams().next()?)
    }

    /// Parses the subparameter at `index` as a `u32`, if present and valid.
    #[must_use]
    pub fn subparam(&self, index: usize) -> Option<u32> {
        decimal(self.subparams().nth(index)?)
    }
}

impl fmt::Debug for Param<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Param({:?})", String::from_utf8_lossy(self.raw))
    }
}

/// Parses ASCII decimal digits into a `u32`, returning `None` on empty input, non-digits, or overflow.
#[must_use]
pub fn decimal(digits: &[u8]) -> Option<u32> {
    if digits.is_empty() {
        return None;
    }
    digits.iter().try_fold(0_u32, |value, &byte| {
        let digit = byte.checked_sub(b'0').filter(|digit| *digit <= 9)?;
        value.checked_mul(10)?.checked_add(u32::from(digit))
    })
}

fn signed(text: &[u8]) -> Option<i32> {
    match text {
        [b'-', digits @ ..] => {
            let magnitude = i64::from(decimal(digits)?);
            i32::try_from(-magnitude).ok()
        }
        digits => i32::try_from(decimal(digits)?).ok(),
    }
}

const ESC: u8 = 0x1b;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
const BEL: u8 = 0x07;
const DEL: u8 = 0x7f;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    EscapeIntermediate,
    Ss3,
    CsiEntry,
    CsiParam,
    CsiIntermediate,
    CsiIgnore,
    DcsEntry,
    DcsParam,
    DcsIntermediate,
    DcsData,
    DcsEscape,
    String(StringKind),
    StringEscape(StringKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StringKind {
    Osc,
    Apc,
    /// SOS, PM, or a dropped DCS body discarded until its terminator.
    Ignored,
}

/// Streaming terminal escape-sequence tokenizer (see the [module documentation](self)).
///
/// ```
/// use tgk_protocol::parser::{Parser, Token};
///
/// let mut parser = Parser::new();
/// let mut tokens = Vec::new();
/// parser.advance(b"a\x1b[?62;22c", |token| tokens.push(format!("{token:?}")));
/// assert_eq!(tokens.len(), 2);
/// assert_eq!(tokens[0], "Char('a')");
/// ```
#[derive(Debug, Clone)]
pub struct Parser {
    state: State,
    limits: Limits,
    stats: Stats,
    /// Raw parameter bytes; an optional private marker occupies index 0.
    params: Vec<u8>,
    intermediates: [u8; 2],
    intermediate_count: usize,
    dcs_final: u8,
    string: Vec<u8>,
    string_oversized: bool,
    params_oversized: bool,
    /// Raw bytes of the current escape sequence for [`Parser::flush_escape`]; cleared once the
    /// sequence grows past `MAX_PENDING`.
    pending: Vec<u8>,
    /// True when parsing terminal input (see [`Parser::for_input`]).
    input: bool,
    utf8: [u8; 4],
    utf8_len: usize,
    utf8_needed: usize,
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Parser {
    /// Creates a parser with [`Limits::DEFAULT`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(Limits::default())
    }

    /// Creates a parser configured for terminal input (replies and key events).
    ///
    /// Because terminals never emit ESC-intermediate sequences as input, `ESC` followed by
    /// `0x20..=0x2f` (space through `/`) is emitted immediately as [`Token::Control`]`(0x1b)`
    /// plus the character (Alt+key).
    #[must_use]
    pub fn for_input() -> Self {
        Self {
            input: true,
            ..Self::new()
        }
    }

    /// Creates a parser with custom [`Limits`].
    #[must_use]
    pub fn with_limits(limits: Limits) -> Self {
        Self {
            state: State::Ground,
            limits,
            stats: Stats::default(),
            params: Vec::new(),
            intermediates: [0; 2],
            intermediate_count: 0,
            dcs_final: 0,
            string: Vec::new(),
            string_oversized: false,
            params_oversized: false,
            pending: Vec::new(),
            input: false,
            utf8: [0; 4],
            utf8_len: 0,
            utf8_needed: 0,
        }
    }

    /// Returns statistics on malformed, oversized, and invalid UTF-8 input seen so far.
    #[must_use]
    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Returns `true` when the parser is not inside an escape sequence, string, or UTF-8 character.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.state == State::Ground && self.utf8_needed == 0
    }

    /// Returns `true` if an incomplete escape sequence short enough to have been typed (at most
    /// 64 bytes) is waiting for more input or a timeout flush via [`Parser::flush_escape`].
    ///
    /// Legacy terminals encode Alt+key as `ESC` + key, so Alt+`[` begins a CSI and Alt+Shift+`P`
    /// begins a DCS. Longer sequences are treated as in-flight terminal replies and wait for their
    /// terminator.
    #[must_use]
    pub fn has_pending_escape(&self) -> bool {
        self.state != State::Ground && !self.pending.is_empty()
    }

    /// Flushes a short pending escape sequence after an input pause, reinterpreting it as raw
    /// typed keys (for example, `ESC P` becomes [`Token::Control`]`(0x1b)` followed by `'P'`).
    ///
    /// Does nothing if [`Parser::has_pending_escape`] is `false`.
    pub fn flush_escape(&mut self, mut sink: impl FnMut(Token<'_>)) {
        // Each iteration consumes the leading ESC and re-parses the remaining bytes, so this terminates.
        while self.has_pending_escape() {
            let pending = std::mem::take(&mut self.pending);
            self.state = State::Ground;
            sink(Token::Control(ESC));
            self.advance(&pending[1..], &mut sink);
        }
    }

    /// Feeds `bytes` into the parser, invoking `sink` for each completed token.
    pub fn advance(&mut self, bytes: &[u8], mut sink: impl FnMut(Token<'_>)) {
        let mut index = 0;
        while index < bytes.len() {
            // Bulk-copy string payload runs up to the next C0 control byte.
            if let Some(run) = self.string_run(&bytes[index..]) {
                self.record(&bytes[index..index + run]);
                self.push_string(&bytes[index..index + run]);
                index += run;
                continue;
            }
            self.step(bytes[index], &mut sink);
            index += 1;
        }
    }

    fn string_run(&self, bytes: &[u8]) -> Option<usize> {
        match self.state {
            State::String(_) | State::DcsData => {
                let run = scan::find(bytes, |byte| byte < 0x20).unwrap_or(bytes.len());
                (run > 0).then_some(run)
            }
            _ => None,
        }
    }

    fn push_string(&mut self, bytes: &[u8]) {
        if self.state == State::String(StringKind::Ignored) || self.string_oversized {
            return;
        }
        if self.string.len() + bytes.len() > self.limits.string {
            self.string_oversized = true;
            self.string.clear();
        } else {
            self.string.extend_from_slice(bytes);
        }
    }

    fn record(&mut self, bytes: &[u8]) {
        if self.pending.is_empty() {
            return;
        }
        if self.pending.len() + bytes.len() > MAX_PENDING {
            self.pending.clear();
        } else {
            self.pending.extend_from_slice(bytes);
        }
    }

    fn step(&mut self, byte: u8, sink: &mut impl FnMut(Token<'_>)) {
        if self.state != State::Ground {
            self.record(&[byte]);
        }
        // CAN and SUB cancel any sequence in progress.
        if matches!(byte, CAN | SUB) && self.state != State::Ground {
            self.stats.malformed += 1;
            self.state = State::Ground;
            return;
        }
        match self.state {
            State::Ground => self.ground(byte, sink),
            State::Escape => self.escape(byte, sink),
            State::EscapeIntermediate => self.escape_intermediate(byte, sink),
            State::Ss3 => self.ss3(byte, sink),
            State::CsiEntry | State::CsiParam => self.csi_param(byte, sink),
            State::CsiIntermediate => self.csi_intermediate(byte, sink),
            State::CsiIgnore => self.csi_ignore(byte, sink),
            State::DcsEntry | State::DcsParam => self.dcs_param(byte, sink),
            State::DcsIntermediate => self.dcs_intermediate(byte, sink),
            State::DcsData => self.dcs_data(byte),
            State::DcsEscape => self.dcs_escape(byte, sink),
            State::String(StringKind::Osc) => self.osc_data(byte, sink),
            State::String(kind) => self.string_data(byte, kind),
            State::StringEscape(kind) => self.string_escape(byte, kind, sink),
        }
    }

    fn ground(&mut self, byte: u8, sink: &mut impl FnMut(Token<'_>)) {
        if self.utf8_needed > 0 {
            if (0x80..0xc0).contains(&byte) && self.utf8_continues(byte) {
                self.utf8[self.utf8_len] = byte;
                self.utf8_len += 1;
                if self.utf8_len == self.utf8_needed {
                    self.utf8_needed = 0;
                    let decoded = std::str::from_utf8(&self.utf8[..self.utf8_len])
                        .ok()
                        .and_then(|text| text.chars().next());
                    sink(Token::Char(decoded.unwrap_or(char::REPLACEMENT_CHARACTER)));
                }
                return;
            }
            // Incomplete UTF-8 sequence: emit replacement and re-process this byte.
            self.utf8_needed = 0;
            self.stats.invalid_utf8 += 1;
            sink(Token::Char(char::REPLACEMENT_CHARACTER));
        }
        match byte {
            ESC => self.enter_escape(),
            0x00..=0x1f | DEL => sink(Token::Control(byte)),
            0x20..=0x7e => sink(Token::Char(char::from(byte))),
            0xc2..=0xf4 => {
                self.utf8[0] = byte;
                self.utf8_len = 1;
                self.utf8_needed = match byte {
                    0xc2..=0xdf => 2,
                    0xe0..=0xef => 3,
                    _ => 4,
                };
            }
            _ => {
                self.stats.invalid_utf8 += 1;
                sink(Token::Char(char::REPLACEMENT_CHARACTER));
            }
        }
    }

    /// Validates the second byte of a multi-byte UTF-8 sequence to reject overlong encodings,
    /// surrogates, and code points above `U+10FFFF`.
    fn utf8_continues(&self, byte: u8) -> bool {
        if self.utf8_len != 1 {
            return true;
        }
        match self.utf8[0] {
            0xe0 => byte >= 0xa0,
            0xed => byte < 0xa0,
            0xf0 => byte >= 0x90,
            0xf4 => byte < 0x90,
            _ => true,
        }
    }

    fn enter_escape(&mut self) {
        self.state = State::Escape;
        self.intermediate_count = 0;
        self.pending.clear();
        self.pending.push(ESC);
    }

    fn escape(&mut self, byte: u8, sink: &mut impl FnMut(Token<'_>)) {
        match byte {
            ESC => {
                // The first ESC began nothing: report it, and start again.
                sink(Token::Control(ESC));
                self.enter_escape();
            }
            0x00..=0x1f | DEL => {
                // An Alt prefix for a control key, such as Alt+Enter.
                sink(Token::Control(ESC));
                sink(Token::Control(byte));
                self.state = State::Ground;
            }
            0x20..=0x2f if self.input => {
                sink(Token::Control(ESC));
                sink(Token::Char(char::from(byte)));
                self.state = State::Ground;
            }
            0x20..=0x2f => {
                self.collect_intermediate(byte);
                self.state = State::EscapeIntermediate;
            }
            b'[' => self.enter_header(State::CsiEntry),
            b'P' => self.enter_header(State::DcsEntry),
            b']' => self.enter_string(StringKind::Osc),
            b'_' => self.enter_string(StringKind::Apc),
            b'X' | b'^' => self.enter_string(StringKind::Ignored),
            b'O' => self.state = State::Ss3,
            0x30..=0x7e => {
                self.state = State::Ground;
                sink(Token::Esc(Esc {
                    intermediates: &[],
                    final_byte: byte,
                }));
            }
            _ => {
                // A non-ASCII byte: the ESC was an Alt prefix for a character.
                sink(Token::Control(ESC));
                self.state = State::Ground;
                self.ground(byte, sink);
            }
        }
    }

    fn escape_intermediate(&mut self, byte: u8, sink: &mut impl FnMut(Token<'_>)) {
        match byte {
            ESC => {
                self.stats.malformed += 1;
                self.enter_escape();
            }
            0x00..=0x1f => sink(Token::Control(byte)),
            0x20..=0x2f => self.collect_intermediate(byte),
            0x30..=0x7e => {
                self.state = State::Ground;
                let Some(intermediates) = self.intermediates() else {
                    self.stats.oversized += 1;
                    return;
                };
                sink(Token::Esc(Esc {
                    intermediates,
                    final_byte: byte,
                }));
            }
            DEL => {}
            _ => self.abandon(byte, sink),
        }
    }

    fn ss3(&mut self, byte: u8, sink: &mut impl FnMut(Token<'_>)) {
        if (0x40..=0x7e).contains(&byte) {
            self.state = State::Ground;
            sink(Token::Ss3(byte));
        } else {
            // Not a key: the bytes were Alt+O followed by something else.
            sink(Token::Control(ESC));
            sink(Token::Char('O'));
            self.state = State::Ground;
            self.step(byte, sink);
        }
    }

    fn enter_header(&mut self, state: State) {
        self.state = state;
        self.params.clear();
        self.params_oversized = false;
        self.intermediate_count = 0;
    }

    fn enter_string(&mut self, kind: StringKind) {
        self.state = State::String(kind);
        self.string.clear();
        self.string_oversized = false;
    }

    fn intermediates(&self) -> Option<&[u8]> {
        self.intermediates.get(..self.intermediate_count)
    }

    fn collect_intermediate(&mut self, byte: u8) {
        if let Some(slot) = self.intermediates.get_mut(self.intermediate_count) {
            *slot = byte;
        }
        // Letting count exceed the array length flags the sequence as oversized.
        self.intermediate_count = self.intermediate_count.saturating_add(1);
    }

    fn collect_param(&mut self, byte: u8) -> bool {
        let at_start = self.params.is_empty();
        let allowed = match byte {
            b'0'..=b'9' | b':' | b';' => true,
            // Private markers are only valid before any parameter digits.
            b'<'..=b'?' => at_start,
            // Leading `-` is allowed for negative SGR-Pixels mouse coordinates.
            b'-' => matches!(self.params.last(), None | Some(b';' | b':' | b'<'..=b'?')),
            _ => false,
        };
        if !allowed {
            return false;
        }
        if self.params.len() >= self.limits.params {
            self.params_oversized = true;
            return false;
        }
        self.params.push(byte);
        true
    }

    fn header(&self) -> (Option<u8>, Params<'_>) {
        match self.params.split_first() {
            Some((&marker, rest)) if (b'<'..=b'?').contains(&marker) => {
                (Some(marker), Params { raw: rest })
            }
            _ => (None, Params { raw: &self.params }),
        }
    }

    fn csi_param(&mut self, byte: u8, sink: &mut impl FnMut(Token<'_>)) {
        match byte {
            ESC => self.interrupted(),
            0x00..=0x1f => sink(Token::Control(byte)),
            b'0'..=b'?' | b'-' => {
                if self.collect_param(byte) {
                    self.state = State::CsiParam;
                } else if byte == b'-' && !self.params_oversized {
                    // A `-` after a digit is an intermediate byte.
                    self.collect_intermediate(byte);
                    self.state = State::CsiIntermediate;
                } else {
                    self.state = State::CsiIgnore;
                }
            }
            0x20..=0x2f => {
                self.collect_intermediate(byte);
                self.state = State::CsiIntermediate;
            }
            0x40..=0x7e => self.dispatch_csi(byte, sink),
            DEL => {}
            _ => self.abandon(byte, sink),
        }
    }

    fn csi_intermediate(&mut self, byte: u8, sink: &mut impl FnMut(Token<'_>)) {
        match byte {
            ESC => self.interrupted(),
            0x00..=0x1f => sink(Token::Control(byte)),
            0x20..=0x2f => self.collect_intermediate(byte),
            0x30..=0x3f => self.state = State::CsiIgnore,
            0x40..=0x7e => self.dispatch_csi(byte, sink),
            DEL => {}
            _ => self.abandon(byte, sink),
        }
    }

    fn csi_ignore(&mut self, byte: u8, sink: &mut impl FnMut(Token<'_>)) {
        match byte {
            ESC => self.interrupted(),
            0x00..=0x1f => sink(Token::Control(byte)),
            0x40..=0x7e => {
                if self.params_oversized {
                    self.stats.oversized += 1;
                } else {
                    self.stats.malformed += 1;
                }
                self.state = State::Ground;
            }
            0x20..=0x3f | DEL => {}
            _ => self.abandon(byte, sink),
        }
    }

    fn dispatch_csi(&mut self, final_byte: u8, sink: &mut impl FnMut(Token<'_>)) {
        self.state = State::Ground;
        let Some(intermediates) = self.intermediates() else {
            self.stats.oversized += 1;
            return;
        };
        let (private, params) = self.header();
        sink(Token::Csi(Csi {
            private,
            params,
            intermediates,
            final_byte,
        }));
    }

    fn dcs_param(&mut self, byte: u8, sink: &mut impl FnMut(Token<'_>)) {
        match byte {
            ESC => self.interrupted(),
            0x00..=0x1f | DEL => {}
            b'0'..=b'?' => {
                if self.collect_param(byte) {
                    self.state = State::DcsParam;
                } else if self.params_oversized {
                    self.stats.oversized += 1;
                    self.enter_string(StringKind::Ignored);
                } else {
                    self.drop_dcs();
                }
            }
            0x20..=0x2f => {
                self.collect_intermediate(byte);
                self.state = State::DcsIntermediate;
            }
            0x40..=0x7e => self.enter_dcs_data(byte),
            _ => self.abandon(byte, sink),
        }
    }

    fn dcs_intermediate(&mut self, byte: u8, sink: &mut impl FnMut(Token<'_>)) {
        match byte {
            ESC => self.interrupted(),
            0x00..=0x1f | DEL => {}
            0x20..=0x2f => self.collect_intermediate(byte),
            0x30..=0x3f => self.drop_dcs(),
            0x40..=0x7e => self.enter_dcs_data(byte),
            _ => self.abandon(byte, sink),
        }
    }

    fn drop_dcs(&mut self) {
        self.stats.malformed += 1;
        self.enter_string(StringKind::Ignored);
    }

    fn enter_dcs_data(&mut self, final_byte: u8) {
        if self.intermediates().is_none() {
            self.stats.oversized += 1;
            self.enter_string(StringKind::Ignored);
            return;
        }
        self.dcs_final = final_byte;
        self.state = State::DcsData;
        self.string.clear();
        self.string_oversized = false;
    }

    fn dcs_data(&mut self, byte: u8) {
        match byte {
            ESC => self.state = State::DcsEscape,
            // Other C0 controls are ignored in a string.
            0x00..=0x1f => {}
            _ => self.push_string(&[byte]),
        }
    }

    fn dcs_escape(&mut self, byte: u8, sink: &mut impl FnMut(Token<'_>)) {
        match byte {
            b'\\' => {
                self.state = State::Ground;
                if self.string_oversized {
                    self.stats.oversized += 1;
                    return;
                }
                let (private, params) = self.header();
                sink(Token::Dcs(Dcs {
                    private,
                    params,
                    // Already validated in `enter_dcs_data`.
                    intermediates: self.intermediates().unwrap_or_default(),
                    final_byte: self.dcs_final,
                    data: &self.string,
                }));
            }
            ESC => {
                // tmux passthrough escapes inner ESC bytes by doubling them.
                self.state = State::DcsData;
                self.push_string(&[ESC]);
            }
            _ => {
                self.interrupted();
                // The interrupting sequence started at the preceding ESC.
                self.record(&[byte]);
                self.escape(byte, sink);
            }
        }
    }

    fn osc_data(&mut self, byte: u8, sink: &mut impl FnMut(Token<'_>)) {
        match byte {
            BEL => self.dispatch_string(StringKind::Osc, Terminator::Bel, sink),
            ESC => self.state = State::StringEscape(StringKind::Osc),
            // Other C0 controls are ignored in a string.
            _ => {}
        }
    }

    fn string_data(&mut self, byte: u8, kind: StringKind) {
        if byte == ESC {
            self.state = State::StringEscape(kind);
        }
    }

    fn string_escape(&mut self, byte: u8, kind: StringKind, sink: &mut impl FnMut(Token<'_>)) {
        match byte {
            b'\\' => self.dispatch_string(kind, Terminator::St, sink),
            ESC => self.interrupted(),
            _ => {
                self.interrupted();
                // The interrupting sequence started at the preceding ESC.
                self.record(&[byte]);
                self.escape(byte, sink);
            }
        }
    }

    fn dispatch_string(
        &mut self,
        kind: StringKind,
        terminator: Terminator,
        sink: &mut impl FnMut(Token<'_>),
    ) {
        self.state = State::Ground;
        if self.string_oversized {
            self.stats.oversized += 1;
            return;
        }
        match kind {
            StringKind::Osc => sink(Token::Osc(Osc {
                data: &self.string,
                terminator,
            })),
            StringKind::Apc => sink(Token::Apc(&self.string)),
            StringKind::Ignored => {}
        }
    }

    fn interrupted(&mut self) {
        self.stats.malformed += 1;
        self.enter_escape();
    }

    /// Drops an incomplete escape sequence upon seeing a non-ASCII byte and re-parses the byte as text.
    fn abandon(&mut self, byte: u8, sink: &mut impl FnMut(Token<'_>)) {
        self.stats.malformed += 1;
        self.state = State::Ground;
        self.ground(byte, sink);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_rng::Rng;

    fn tokens(bytes: &[u8]) -> Vec<String> {
        let mut parser = Parser::new();
        let mut out = Vec::new();
        parser.advance(bytes, |token| out.push(describe(token)));
        out
    }

    fn describe(token: Token<'_>) -> String {
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        match token {
            Token::Char(c) => format!("char {c:?}"),
            Token::Control(byte) => format!("control {byte:#04x}"),
            Token::Esc(esc) => format!(
                "esc {:?} {}",
                text(esc.intermediates),
                char::from(esc.final_byte)
            ),
            Token::Csi(csi) => format!(
                "csi {} {:?} {:?} {}",
                csi.private
                    .map_or(String::new(), |marker| char::from(marker).to_string()),
                text(csi.params.as_bytes()),
                text(csi.intermediates),
                char::from(csi.final_byte)
            ),
            Token::Ss3(byte) => format!("ss3 {}", char::from(byte)),
            Token::Osc(osc) => format!("osc {:?} {:?}", text(osc.data), osc.terminator),
            Token::Dcs(dcs) => format!(
                "dcs {} {:?} {:?} {} {:?}",
                dcs.private
                    .map_or(String::new(), |marker| char::from(marker).to_string()),
                text(dcs.params.as_bytes()),
                text(dcs.intermediates),
                char::from(dcs.final_byte),
                text(dcs.data)
            ),
            Token::Apc(data) => format!("apc {:?}", text(data)),
        }
    }

    #[test]
    fn text_and_controls() {
        assert_eq!(
            tokens(b"a\r\n\x7f\x00"),
            [
                "char 'a'",
                "control 0x0d",
                "control 0x0a",
                "control 0x7f",
                "control 0x00"
            ]
        );
    }

    #[test]
    fn utf8_text() {
        assert_eq!(
            tokens("é€\u{10EEEE}".as_bytes()),
            ["char 'é'", "char '€'", "char '\\u{10eeee}'"]
        );
        // Invalid sequences become U+FFFD, and the next byte is read afresh.
        assert_eq!(tokens(b"\xc3a"), ["char '\u{fffd}'", "char 'a'"]);
        assert_eq!(tokens(b"\xff"), ["char '\u{fffd}'"]);
        // Overlong, surrogate and out-of-range forms.
        assert_eq!(tokens(b"\xe0\x80\x80").len(), 3);
        assert_eq!(tokens(b"\xed\xa0\x80")[0], "char '\u{fffd}'");
        assert_eq!(tokens(b"\xf4\x90\x80\x80")[0], "char '\u{fffd}'");
        // A character split between calls.
        let mut parser = Parser::new();
        let mut out = Vec::new();
        parser.advance(b"\xe2\x82", |token| out.push(describe(token)));
        assert!(out.is_empty() && !parser.is_idle());
        parser.advance(b"\xac", |token| out.push(describe(token)));
        assert_eq!(out, ["char '€'"]);
    }

    #[test]
    fn csi_sequences() {
        assert_eq!(tokens(b"\x1b[?62;22;52c"), ["csi ? \"62;22;52\" \"\" c"]);
        assert_eq!(tokens(b"\x1b[?2026;2$y"), ["csi ? \"2026;2\" \"$\" y"]);
        assert_eq!(tokens(b"\x1b[97;5:3u"), ["csi  \"97;5:3\" \"\" u"]);
        assert_eq!(tokens(b"\x1b[<35;-4;12M"), ["csi < \"35;-4;12\" \"\" M"]);
        assert_eq!(tokens(b"\x1b[A"), ["csi  \"\" \"\" A"]);
        assert_eq!(tokens(b"\x1b[2 q"), ["csi  \"2\" \" \" q"]);
        // A `-` after a digit is an intermediate.
        assert_eq!(tokens(b"\x1b[5-p"), ["csi  \"5\" \"-\" p"]);
    }

    #[test]
    fn controls_inside_sequences_are_executed() {
        assert_eq!(
            tokens(b"\x1b[1\r;2H"),
            ["control 0x0d", "csi  \"1;2\" \"\" H"]
        );
    }

    #[test]
    fn malformed_sequences_are_dropped_and_counted() {
        let mut parser = Parser::new();
        let mut out = Vec::new();
        // A private marker after parameters, a canceled sequence, an interrupted one.
        parser.advance(b"\x1b[1?2hX\x1b[1\x18Y\x1b[2\x1b[3m", |token| {
            out.push(describe(token));
        });
        assert_eq!(out, ["char 'X'", "char 'Y'", "csi  \"3\" \"\" m"]);
        assert_eq!(parser.stats().malformed, 3);
    }

    #[test]
    fn oversized_parameters_drop_the_sequence() {
        let limits = Limits {
            params: 4,
            string: 64,
        };
        // The limit is reached before a sign, a digit, or an intermediate.
        for input in [&b"\x1b[1;2;-m"[..], b"\x1b[1;2;3m", b"\x1b[1;2;3$p"] {
            let mut parser = Parser::with_limits(limits);
            parser.advance(input, |token| panic!("{input:?}: {}", describe(token)));
            assert_eq!(parser.stats().oversized, 1, "{input:?}");
            assert!(parser.is_idle());
        }
        // Up to the limit, the sequence is whole.
        let mut parser = Parser::with_limits(limits);
        let mut out = Vec::new();
        parser.advance(b"\x1b[1;-2m", |token| out.push(describe(token)));
        assert_eq!(out, ["csi  \"1;-2\" \"\" m"]);
    }

    #[test]
    fn escape_sequences() {
        assert_eq!(tokens(b"\x1b7"), ["esc \"\" 7"]);
        assert_eq!(tokens(b"\x1b(B"), ["esc \"(\" B"]);
        assert_eq!(tokens(b"\x1bOP"), ["ss3 P"]);
        // Alt+key in legacy encodings.
        assert_eq!(tokens(b"\x1bx"), ["esc \"\" x"]);
        assert_eq!(tokens("\x1bé".as_bytes()), ["control 0x1b", "char 'é'"]);
        assert_eq!(tokens(b"\x1b\x1b[A"), ["control 0x1b", "csi  \"\" \"\" A"]);
        assert_eq!(
            tokens(b"\x1bO\x7f"),
            ["control 0x1b", "char 'O'", "control 0x7f"]
        );
        assert_eq!(tokens(b"\x1b\r"), ["control 0x1b", "control 0x0d"]);
        assert_eq!(tokens(b"\x1b\x7f"), ["control 0x1b", "control 0x7f"]);
    }

    #[test]
    fn input_parsers_read_escape_and_space_to_slash_as_alt_keys() {
        let mut parser = Parser::for_input();
        let mut out = Vec::new();
        parser.advance(b"\x1b a\x1b(\x1b(\x1b-  B\x1b(B", |token| {
            out.push(describe(token));
        });
        assert_eq!(
            out,
            [
                "control 0x1b",
                "char ' '",
                "char 'a'",
                "control 0x1b",
                "char '('",
                "control 0x1b",
                "char '('",
                "control 0x1b",
                "char '-'",
                "char ' '",
                "char ' '",
                "char 'B'",
                "control 0x1b",
                "char '('",
                "char 'B'",
            ]
        );
        assert!(!parser.has_pending_escape());
        assert_eq!(parser.stats(), Stats::default());
        // Every other sequence reads as it does in program output.
        assert_eq!(tokens(b"\x1b(B"), ["esc \"(\" B"]);
        let mut out = Vec::new();
        parser.advance(b"\x1b[?62c\x1bOP\x1bP>|kitty\x1b\\", |token| {
            out.push(describe(token));
        });
        assert_eq!(
            out,
            [
                "csi ? \"62\" \"\" c",
                "ss3 P",
                "dcs > \"\" \"\" | \"kitty\"",
            ]
        );
    }

    #[test]
    fn pending_sequences_flush_as_the_keys_that_typed_them() {
        for (input, expected) in [
            (&b"\x1b"[..], &["control 0x1b"][..]),
            (b"\x1b[", &["control 0x1b", "char '['"]),
            (b"\x1bO", &["control 0x1b", "char 'O'"]),
            (b"\x1b ", &["control 0x1b", "char ' '"]),
            // More intermediates than a sequence may have.
            (
                b"\x1b   ",
                &["control 0x1b", "char ' '", "char ' '", "char ' '"],
            ),
            (
                b"\x1b[1;",
                &["control 0x1b", "char '['", "char '1'", "char ';'"],
            ),
            // String introducers, with what was typed after them, controls included.
            (b"\x1bP", &["control 0x1b", "char 'P'"]),
            (
                b"\x1bPhi",
                &["control 0x1b", "char 'P'", "char 'h'", "char 'i'"],
            ),
            (
                b"\x1b]1\r2",
                &[
                    "control 0x1b",
                    "char ']'",
                    "char '1'",
                    "control 0x0d",
                    "char '2'",
                ],
            ),
            (b"\x1bX", &["control 0x1b", "char 'X'"]),
            (b"\x1b^a", &["control 0x1b", "char '^'", "char 'a'"]),
            // A trailing ESC becomes its own standalone Escape key.
            (
                b"\x1b_G\x1b",
                &["control 0x1b", "char '_'", "char 'G'", "control 0x1b"],
            ),
        ] {
            let mut parser = Parser::new();
            parser.advance(input, |_| panic!("nothing is complete"));
            assert!(parser.has_pending_escape(), "{input:?}");
            let mut out = Vec::new();
            parser.flush_escape(|token| out.push(describe(token)));
            assert_eq!(out, expected, "{input:?}");
            assert!(parser.is_idle());
            assert_eq!(parser.stats(), Stats::default());
        }
    }

    #[test]
    fn a_sequence_too_long_to_be_typed_waits_for_its_end() {
        let mut parser = Parser::new();
        let mut out = Vec::new();
        let body = "a".repeat(MAX_PENDING);
        parser.advance(format!("\x1b_G{body}").as_bytes(), |_| {});
        assert!(!parser.has_pending_escape());
        parser.flush_escape(|_| panic!("nothing to flush"));
        parser.advance(b"\x1b\\", |token| out.push(describe(token)));
        assert_eq!(out, [format!("apc \"G{body}\"")]);
        // Nothing to flush between sequences.
        parser.advance(b"x\x1b[A", |_| {});
        assert!(!parser.has_pending_escape());
        parser.flush_escape(|_| panic!("nothing to flush"));
    }

    #[test]
    fn string_sequences() {
        assert_eq!(
            tokens(b"\x1b]11;rgb:1d1d/1f1f/2121\x1b\\"),
            ["osc \"11;rgb:1d1d/1f1f/2121\" St"]
        );
        assert_eq!(tokens(b"\x1b]10;?\x07"), ["osc \"10;?\" Bel"]);
        assert_eq!(tokens(b"\x1b_Gi=31;OK\x1b\\"), ["apc \"Gi=31;OK\""]);
        assert_eq!(
            tokens(b"\x1bP>|ghostty 1.4.0\x1b\\"),
            ["dcs > \"\" \"\" | \"ghostty 1.4.0\""]
        );
        assert_eq!(
            tokens(b"\x1bP1+r544e=787465726d\x1b\\"),
            ["dcs  \"1\" \"+\" r \"544e=787465726d\""]
        );
        // SOS and PM are ignored.
        assert_eq!(tokens(b"\x1bXhidden\x1b\\\x1b^also\x1b\\x"), ["char 'x'"]);
    }

    #[test]
    fn tmux_passthrough_undoubles_escapes() {
        assert_eq!(
            tokens(b"\x1bPtmux;\x1b\x1b_Ga=d\x1b\x1b\\\x1b\\"),
            ["dcs  \"\" \"\" t \"mux;\\u{1b}_Ga=d\\u{1b}\\\\\""]
        );
        let passthrough = |bytes: &[u8]| {
            let mut body = None;
            Parser::new().advance(bytes, |token| {
                if let Token::Dcs(dcs) = token {
                    body = Some(dcs.tmux_passthrough().map(<[u8]>::to_vec));
                }
            });
            body.expect("a device control string")
        };
        assert_eq!(
            passthrough(b"\x1bPtmux;\x1b\x1b[c\x1b\\").as_deref(),
            Some(&b"\x1b[c"[..])
        );
        assert_eq!(passthrough(b"\x1bPtmux;\x1b\\").as_deref(), Some(&b""[..]));
        // Standard non-passthrough DCS replies (like XTVERSION) return None.
        for other in [
            &b"\x1bP>|tmux 3.8\x1b\\"[..],
            b"\x1bP1tmux;x\x1b\\",
            b"\x1bPtmuxx\x1b\\",
            b"\x1bP$t\x1b\\",
        ] {
            assert_eq!(passthrough(other), None, "{other:?}");
        }
    }

    #[test]
    fn strings_split_across_calls() {
        let mut parser = Parser::new();
        let mut out = Vec::new();
        for piece in [&b"\x1b_Gi=7;"[..], b"OK", b"\x1b", b"\\"] {
            parser.advance(piece, |token| out.push(describe(token)));
        }
        assert_eq!(out, ["apc \"Gi=7;OK\""]);
    }

    #[test]
    fn interrupted_and_canceled_strings_are_dropped() {
        let mut parser = Parser::new();
        let mut out = Vec::new();
        parser.advance(b"\x1b_Gi=1;O\x1b[2Ja\x1b]11;\x18b", |token| {
            out.push(describe(token));
        });
        assert_eq!(out, ["csi  \"2\" \"\" J", "char 'a'", "char 'b'"]);
        assert_eq!(parser.stats().malformed, 2);
    }

    #[test]
    fn limits_are_enforced() {
        let limits = Limits {
            params: 4,
            string: 8,
        };
        let mut parser = Parser::with_limits(limits);
        let mut out = Vec::new();
        parser.advance(
            b"\x1b[12345mA\x1b_123456789\x1b\\B\x1b_12345678\x1b\\",
            |token| {
                out.push(describe(token));
            },
        );
        assert_eq!(out, ["char 'A'", "char 'B'", "apc \"12345678\""]);
        assert_eq!(parser.stats().oversized, 2);
        // Three intermediates exceed the two the parser keeps.
        let mut parser = Parser::new();
        parser.advance(b"\x1b[1 !\"pC", |token| out.push(describe(token)));
        assert_eq!(out.last().map(String::as_str), Some("char 'C'"));
        assert_eq!(parser.stats().oversized, 1);
    }

    #[test]
    fn params_split_into_values() {
        let params = Params::new(b"97;5:3;;-12;99999999999");
        assert_eq!(params.len(), 5);
        assert_eq!(params.value(0), Some(97));
        let modifiers = params.get(1).unwrap();
        assert_eq!(
            (modifiers.value(), modifiers.subparam(1)),
            (Some(5), Some(3))
        );
        assert!(params.get(2).unwrap().is_empty());
        assert_eq!(params.value(2), None);
        assert_eq!(params.get(3).unwrap().signed(), Some(-12));
        assert_eq!(params.value(3), None);
        assert_eq!(params.value(4), None, "overflow");
        assert_eq!(params.get(5), None);
        assert_eq!(Params::new(b"").len(), 0);
        assert_eq!(Params::new(b"").iter().count(), 0);
        assert_eq!(Params::new(b";").len(), 2);
        assert_eq!(
            Params::new(b"-2147483648").get(0).unwrap().signed(),
            Some(i32::MIN)
        );
        assert_eq!(Params::new(b"-2147483649").get(0).unwrap().signed(), None);
        assert_eq!(Params::new(b"4294967295").value(0), Some(u32::MAX));
    }

    #[test]
    fn random_input_never_panics_and_chunking_does_not_matter() {
        let mut rng = Rng::new(0x5eed_0301);
        let alphabet =
            b"\x1b\x1b\x1b[]P_OX^\\;:?<>-0123456789$ amGy\x07\x18\x1a\x9b\xc3\xa9\xf4\x8e";
        for _ in 0..3000 {
            let len = rng.index(80);
            let input: Vec<u8> = (0..len)
                .map(|_| alphabet[rng.index(alphabet.len())])
                .collect();
            let whole = tokens(&input);
            let mut parser = Parser::new();
            let mut pieces = Vec::new();
            let mut rest = &input[..];
            while !rest.is_empty() {
                let (piece, tail) = rest.split_at(1 + rng.index(rest.len()));
                parser.advance(piece, |token| pieces.push(describe(token)));
                rest = tail;
            }
            assert_eq!(pieces, whole, "{input:?}");
        }
    }
}
