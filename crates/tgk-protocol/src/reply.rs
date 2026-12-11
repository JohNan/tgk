//! Parsers for terminal query replies and unsolicited status reports.
//!
//! [`Reply::parse`] converts a [`Token`] from [`crate::parser`] into a typed [`Reply`], returning
//! `None` for key events, unknown sequences, or malformed replies:
//!
//! | Reply | Sequence |
//! |---|---|
//! | [`Reply::Graphics`] | `APC G i=… ; OK` or `; CODE:message` |
//! | [`Reply::DeviceAttributes`] (DA1) | `CSI ? 62 ; 22 ; 52 c` |
//! | [`Reply::Mode`] (DECRPM) | `CSI ? 2026 ; 2 $ y` |
//! | [`Reply::Version`] (XTVERSION) | `DCS > \| ghostty 1.4.0 ST` |
//! | [`Reply::Color`] (OSC 4, 10, 11, 12) | `OSC 11 ; rgb:1d1d/1f1f/2121 ST` |
//! | [`Reply::TextAreaPixels`], [`Reply::CellPixels`], [`Reply::TextAreaCells`] | `CSI 4 ; h ; w t`, `CSI 6 ; h ; w t`, `CSI 8 ; rows ; cols t` |
//! | [`Reply::Resize`] (in-band, mode 2048) | `CSI 48 ; rows ; cols ; h ; w t` |
//! | [`Reply::CellPoints`] (iTerm2) | `OSC 1337 ; ReportCellSize=17;7;2 ST` |
//! | [`Reply::KeyboardFlags`] | `CSI ? flags u` |
//! | [`Reply::CursorPosition`] (DECXCPR) | `CSI ? row ; col [; page] R` |
//! | [`Reply::CursorPosition`] (CPR, via [`plain_cursor_position`] only) | `CSI row ; col R` |
//! | [`Reply::ColorScheme`] | `CSI ? 997 ; 1 n` (dark), `; 2 n` (light) |
//! | [`Reply::Visibility`] | `CSI ? 999 ; 1 n` (visible), `; 2 n` (hidden) |
//! | [`Reply::OperatingStatus`] (DSR) | `CSI 0 n` |
//!
//! Because anything with write access to the tty could inject fake replies, parsing is strict and
//! bounded, and embedded strings are sanitized via [`printable`].

use std::fmt;
use std::num::NonZeroU32;

use crate::kitty::{Action, ImageId, PlacementId};
use crate::parser::{Csi, Dcs, Osc, Params, Token, decimal};
use crate::sequence::{DecMode, KeyboardFlags};

const MAX_KEYS: usize = 32;
const MAX_ATTRIBUTES: usize = 32;
const MAX_TEXT: usize = 256;

/// A parsed terminal reply or unsolicited status report.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Reply {
    /// Reply to a Kitty graphics command that carried an image id or number.
    Graphics(GraphicsReply),
    /// Primary device attributes (`DA1`), used both for feature flags and as an ordered query fence.
    DeviceAttributes(DeviceAttributes),
    /// DEC or ANSI mode state reply (`DECRPM`).
    Mode(ModeReport),
    /// Terminal name and version (`XTVERSION`).
    Version(TerminalVersion),
    /// Terminal color report (`OSC 4`, `10`, `11`, or `12`).
    Color(ColorReport),
    /// Text-area dimensions in device pixels (`CSI 14 t` reply).
    TextAreaPixels {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
    },
    /// Single-cell dimensions in device pixels (`CSI 16 t` reply).
    CellPixels {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
    },
    /// Text-area dimensions in cells (`CSI 18 t` reply).
    TextAreaCells {
        /// Column count.
        cols: u32,
        /// Row count.
        rows: u32,
    },
    /// In-band window resize notification (DEC mode 2048).
    Resize(ResizeReport),
    /// iTerm2 cell size in points and display scale (`OSC 1337 ; ReportCellSize` reply).
    CellPoints(CellPoints),
    /// Active Kitty keyboard protocol enhancement flags (`CSI ? u` reply).
    KeyboardFlags(KeyboardFlags),
    /// Zero-based cursor position from `DECXCPR` (`CSI ? 6 n`) or plain `CPR` (`CSI 6 n`, parsed
    /// only via [`plain_cursor_position`]).
    CursorPosition {
        /// Zero-based row.
        row: u32,
        /// Zero-based column.
        col: u32,
        /// `true` for extended `DECXCPR`, `false` for plain `CPR`.
        extended: bool,
    },
    /// Light or dark color scheme (`CSI ? 996 n` reply or DEC mode 2031 notification).
    ColorScheme(Scheme),
    /// Window visibility (`CSI ? 998 n` reply or DEC mode 2033 notification, supported by Ghostty).
    Visibility(bool),
    /// Device operating status (`DSR 5` reply: `true` for `CSI 0 n`, `false` for `CSI 3 n`).
    OperatingStatus(bool),
}

impl Reply {
    /// Parses `token` as a terminal reply, returning `None` if it is not a recognized reply.
    #[must_use]
    pub fn parse(token: &Token<'_>) -> Option<Self> {
        match token {
            Token::Apc(body) => GraphicsReply::parse(body).map(Self::Graphics),
            Token::Csi(csi) => parse_csi(csi),
            Token::Dcs(dcs) => parse_dcs(dcs),
            Token::Osc(osc) => ColorReport::parse(osc)
                .map(Self::Color)
                .or_else(|| CellPoints::parse(osc).map(Self::CellPoints)),
            _ => None,
        }
    }
}

fn parse_csi(csi: &Csi<'_>) -> Option<Reply> {
    let params = csi.params;
    match (csi.private, csi.intermediates, csi.final_byte) {
        (Some(b'?'), [], b'c') => DeviceAttributes::parse(params).map(Reply::DeviceAttributes),
        (private, [b'$'], b'y') => ModeReport::parse(private, params).map(Reply::Mode),
        (None, [], b't') => parse_window_report(params),
        (Some(b'?'), [], b'u') => exactly(params, 1)
            .and_then(|()| params.value(0))
            .map(|bits| Reply::KeyboardFlags(KeyboardFlags::from_bits(bits))),
        // Ghostty adds a page number; kitty does not.
        (Some(b'?'), [], b'R') if (2..=3).contains(&params.len()) => cursor_position(params, true),
        (Some(b'?'), [], b'n') => {
            exactly(params, 2)?;
            let value = params.value(1)?;
            match params.value(0)? {
                997 => Scheme::from_code(value).map(Reply::ColorScheme),
                999 => match value {
                    1 => Some(Reply::Visibility(true)),
                    2 => Some(Reply::Visibility(false)),
                    _ => None,
                },
                _ => None,
            }
        }
        (None, [], b'n') => match (params.len(), params.value(0)?) {
            (1, 0) => Some(Reply::OperatingStatus(true)),
            (1, 3) => Some(Reply::OperatingStatus(false)),
            _ => None,
        },
        _ => None,
    }
}

/// Parses a plain cursor position report (`CPR`, `CSI row ; col R`) sent in response to `CSI 6 n`.
///
/// Because `CSI row ; col R` is wire-identical to legacy modified F3 (`CSI 1 ; 2 R` = Shift+F3),
/// [`Reply::parse`] intentionally ignores it. Call this only when explicitly awaiting a `CPR` reply.
#[must_use]
pub fn plain_cursor_position(csi: &Csi<'_>) -> Option<Reply> {
    match (csi.private, csi.intermediates, csi.final_byte) {
        (None, [], b'R') if csi.params.len() == 2 => cursor_position(csi.params, false),
        _ => None,
    }
}

fn cursor_position(params: Params<'_>, extended: bool) -> Option<Reply> {
    let row = params.value(0)?.checked_sub(1)?;
    let col = params.value(1)?.checked_sub(1)?;
    Some(Reply::CursorPosition { row, col, extended })
}

fn exactly(params: Params<'_>, count: usize) -> Option<()> {
    (params.len() == count).then_some(())
}

fn parse_window_report(params: Params<'_>) -> Option<Reply> {
    let value = |index| params.value(index);
    match (params.value(0)?, params.len()) {
        (4, 3) => Some(Reply::TextAreaPixels {
            height: value(1)?,
            width: value(2)?,
        }),
        (6, 3) => Some(Reply::CellPixels {
            height: value(1)?,
            width: value(2)?,
        }),
        (8, 3) => Some(Reply::TextAreaCells {
            rows: value(1)?,
            cols: value(2)?,
        }),
        (48, 5) => Some(Reply::Resize(ResizeReport {
            rows: value(1)?,
            cols: value(2)?,
            height_px: value(3)?,
            width_px: value(4)?,
        })),
        _ => None,
    }
}

fn parse_dcs(dcs: &Dcs<'_>) -> Option<Reply> {
    match (
        dcs.private,
        dcs.params.is_empty(),
        dcs.intermediates,
        dcs.final_byte,
    ) {
        (Some(b'>'), true, [], b'|') => TerminalVersion::parse(dcs.data).map(Reply::Version),
        _ => None,
    }
}

/// Reply to a Kitty graphics command (`APC G keys ; message ST`).
///
/// Terminals reply only when the command carried an image id or number and `q` permits it.
/// The message is either `OK` or `CODE:description` (for example `ENOENT:No image found`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphicsReply {
    /// Image id echoed from the command (`i`).
    pub image: Option<ImageId>,
    /// Image number echoed from the command (`I`).
    pub number: Option<NonZeroU32>,
    /// Placement id echoed from the command (`p`), outside feature replies.
    pub placement: Option<PlacementId>,
    /// 1-based frame index created or edited (`r`), outside feature replies.
    pub frame: Option<NonZeroU32>,
    /// Supported feature keys returned for a feature query (`e`).
    pub feature: Option<FeatureReply>,
    /// `Ok(())` for `OK`, or the parsed [`GraphicsError`].
    pub outcome: Result<(), GraphicsError>,
}

impl GraphicsReply {
    /// Parses a Kitty graphics APC payload (`G<keys>;<message>`).
    #[must_use]
    pub fn parse(body: &[u8]) -> Option<Self> {
        let body = body.strip_prefix(b"G")?;
        let separator = body.iter().position(|&byte| byte == b';')?;
        let (keys, message) = (&body[..separator], &body[separator + 1..]);
        let mut reply = Self {
            image: None,
            number: None,
            placement: None,
            frame: None,
            feature: None,
            outcome: Ok(()),
        };
        let mut echoed = Vec::new();
        for pair in keys
            .split(|&byte| byte == b',')
            .filter(|pair| !pair.is_empty())
        {
            let [key, b'=', value @ ..] = pair else {
                return None;
            };
            if !key.is_ascii_alphabetic() || value.is_empty() || !value.is_ascii() {
                return None;
            }
            match key {
                b'i' => reply.image = Some(ImageId::new(decimal(value)?)?),
                b'I' => reply.number = Some(NonZeroU32::new(decimal(value)?)?),
                b'e' => {
                    let [action] = value else { return None };
                    let action = Action::from_code(*action)?;
                    reply.feature = Some(FeatureReply {
                        action,
                        keys: Vec::new(),
                    });
                }
                _ if echoed.len() < MAX_KEYS => echoed.push((*key, printable(value, MAX_TEXT))),
                _ => {}
            }
        }
        if reply.image.is_none() && reply.number.is_none() {
            return None;
        }
        match &mut reply.feature {
            // In a feature reply, all remaining echoed keys represent supported features.
            Some(feature) => feature.keys = echoed,
            None => {
                for (key, value) in echoed {
                    match key {
                        b'p' => reply.placement = PlacementId::new(decimal(value.as_bytes())?),
                        b'r' => reply.frame = NonZeroU32::new(decimal(value.as_bytes())?),
                        _ => {}
                    }
                }
            }
        }
        reply.outcome = GraphicsError::parse(message);
        Some(reply)
    }

    /// Returns `true` if the terminal replied `OK`.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.outcome.is_ok()
    }
}

/// Supported action and keys returned in response to a [`FeatureQuery`](crate::kitty::FeatureQuery).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureReply {
    /// The queried action confirmed as supported (`e`).
    pub action: Action,
    /// Echoed `(key, value)` pairs confirmed as supported.
    pub keys: Vec<(u8, String)>,
}

impl FeatureReply {
    /// Returns `true` if the reply confirmed support for `key` with `value` (e.g. `b'X'`, `"1"`).
    #[must_use]
    pub fn supports(&self, key: u8, value: &str) -> bool {
        self.keys.iter().any(|(k, v)| *k == key && v == value)
    }
}

/// Error reported by a terminal in response to a Kitty graphics command (e.g. `ENOENT:image not found`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphicsError {
    /// Uppercase error code (such as `ENOENT` or `EINVAL`), or empty if none was present.
    pub code: String,
    /// Human-readable error message from the terminal.
    pub message: String,
}

impl GraphicsError {
    fn parse(message: &[u8]) -> Result<(), Self> {
        if message == b"OK" {
            return Ok(());
        }
        let text = printable(message, MAX_TEXT);
        let error = match text.split_once(':') {
            Some((code, rest))
                if !code.is_empty()
                    && code.len() <= 16
                    && code.bytes().all(|byte| byte.is_ascii_uppercase()) =>
            {
                Self {
                    code: code.to_owned(),
                    message: rest.trim_start().to_owned(),
                }
            }
            _ => Self {
                code: String::new(),
                message: text,
            },
        };
        Err(error)
    }
}

impl fmt::Display for GraphicsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.code.is_empty(), self.message.is_empty()) {
            (true, _) => f.write_str(&self.message),
            (false, true) => f.write_str(&self.code),
            (false, false) => write!(f, "{}: {}", self.code, self.message),
        }
    }
}

impl std::error::Error for GraphicsError {}

/// Primary device attributes (`DA1`), stored inline to avoid heap allocations on fence replies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceAttributes {
    params: [u32; MAX_ATTRIBUTES],
    len: usize,
}

impl DeviceAttributes {
    /// Parses up to `MAX_ATTRIBUTES` parameters, skipping empty ones because kitty emits a
    /// trailing semicolon (`CSI ? 62 ; 52 ; c`).
    fn parse(params: Params<'_>) -> Option<Self> {
        let mut attributes = Self {
            params: [0; MAX_ATTRIBUTES],
            len: 0,
        };
        let present = params.iter().filter(|param| !param.is_empty());
        for (slot, param) in attributes.params.iter_mut().zip(present) {
            *slot = param.value()?;
            attributes.len += 1;
        }
        (attributes.len > 0).then_some(attributes)
    }

    /// Creates a `DeviceAttributes` value from `params` (keeping at most 32 entries).
    #[must_use]
    pub fn new(params: &[u32]) -> Self {
        let mut attributes = Self {
            params: [0; MAX_ATTRIBUTES],
            len: params.len().min(MAX_ATTRIBUTES),
        };
        attributes.params[..attributes.len].copy_from_slice(&params[..attributes.len]);
        attributes
    }

    /// Returns the raw DA1 parameters: conformance level (e.g., 62 for VT220) followed by feature codes.
    #[must_use]
    pub fn params(&self) -> &[u32] {
        &self.params[..self.len]
    }

    /// Returns `true` if the terminal advertises feature `code` (for example, `52` for clipboard).
    #[must_use]
    pub fn has(&self, code: u32) -> bool {
        self.params().iter().skip(1).any(|&param| param == code)
    }
}

/// Mode state reported by `DECRPM`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModeState {
    /// Mode is not recognized by the terminal (`0`).
    NotRecognized,
    /// Mode is currently enabled (`1`).
    Set,
    /// Mode is currently disabled (`2`).
    Reset,
    /// Mode is permanently enabled (`3`).
    PermanentlySet,
    /// Mode is permanently disabled (`4`).
    PermanentlyReset,
}

impl ModeState {
    /// Returns `true` if the terminal recognizes this mode (regardless of its current state).
    #[must_use]
    pub const fn is_recognized(self) -> bool {
        !matches!(self, Self::NotRecognized)
    }

    /// Returns `true` if the mode is enabled (either toggleable or permanently).
    #[must_use]
    pub const fn is_set(self) -> bool {
        matches!(self, Self::Set | Self::PermanentlySet)
    }
}

/// Parsed `DECRPM` reply (`CSI ? mode ; state $ y` for DEC modes, `CSI mode ; state $ y` for ANSI).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ModeReport {
    /// Numeric mode identifier.
    pub mode: u32,
    /// `true` for a DEC private mode (`?`), `false` for a standard ANSI mode.
    pub private: bool,
    /// Reported mode state.
    pub state: ModeState,
}

impl ModeReport {
    /// Returns the [`DecMode`] if this report describes a DEC private mode.
    #[must_use]
    pub fn dec_mode(&self) -> Option<DecMode> {
        let number = u16::try_from(self.mode).ok()?;
        self.private.then_some(DecMode::new(number))
    }

    fn parse(private: Option<u8>, params: Params<'_>) -> Option<Self> {
        let private = match private {
            None => false,
            Some(b'?') => true,
            Some(_) => return None,
        };
        exactly(params, 2)?;
        let state = match params.value(1)? {
            0 => ModeState::NotRecognized,
            1 => ModeState::Set,
            2 => ModeState::Reset,
            3 => ModeState::PermanentlySet,
            4 => ModeState::PermanentlyReset,
            _ => return None,
        };
        Some(Self {
            mode: params.value(0)?,
            private,
            state,
        })
    }
}

/// Terminal name and optional version from `XTVERSION`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalVersion {
    /// Terminal name (for example, `ghostty` or `kitty`).
    pub name: String,
    /// Terminal version string (for example, `1.4.0`), if reported.
    pub version: Option<String>,
}

impl TerminalVersion {
    /// Parses an `XTVERSION` payload in either `name version` (Ghostty, tmux, WezTerm) or
    /// `name(version)` (kitty, xterm, foot) format.
    #[must_use]
    pub fn parse(text: &[u8]) -> Option<Self> {
        let text = printable(text, MAX_TEXT);
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        let (name, version) = match text.split_once('(') {
            Some((name, rest)) if rest.ends_with(')') => (name, Some(&rest[..rest.len() - 1])),
            _ => match text.split_once(' ') {
                Some((name, version)) => (name, Some(version)),
                None => (text, None),
            },
        };
        let name = name.trim();
        let version = version.map(str::trim).filter(|version| !version.is_empty());
        (!name.is_empty()).then(|| Self {
            name: name.to_owned(),
            version: version.map(str::to_owned),
        })
    }
}

impl fmt::Display for TerminalVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)?;
        if let Some(version) = &self.version {
            write!(f, " {version}")?;
        }
        Ok(())
    }
}

/// Color slot identified by an OSC color report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ColorSlot {
    /// Entry in the 256-color palette (`OSC 4`).
    Palette(u8),
    /// Default foreground color (`OSC 10`).
    Foreground,
    /// Default background color (`OSC 11`).
    Background,
    /// Cursor color (`OSC 12`).
    Cursor,
}

/// 16-bit-per-channel RGB color from an X11 color specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rgb16 {
    /// Red channel.
    pub r: u16,
    /// Green channel.
    pub g: u16,
    /// Blue channel.
    pub b: u16,
}

impl Rgb16 {
    /// Converts this 16-bit color to 8-bit `[r, g, b]`, rounding to nearest.
    #[must_use]
    pub fn to_rgb8(self) -> [u8; 3] {
        let narrow = |channel: u16| {
            let value = (u32::from(channel) * 255 + 32_767) / 65_535;
            u8::try_from(value).unwrap_or(u8::MAX)
        };
        [narrow(self.r), narrow(self.g), narrow(self.b)]
    }
}

/// Parsed OSC color report (`OSC 11 ; rgb:rrrr/gggg/bbbb ST`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ColorReport {
    /// Which terminal color slot this report describes.
    pub slot: ColorSlot,
    /// Reported 16-bit RGB color.
    pub color: Rgb16,
}

impl ColorReport {
    fn parse(osc: &Osc<'_>) -> Option<Self> {
        let text = std::str::from_utf8(osc.data).ok()?;
        let (command, rest) = text.split_once(';')?;
        let (slot, spec) = match command {
            "10" => (ColorSlot::Foreground, rest),
            "11" => (ColorSlot::Background, rest),
            "12" => (ColorSlot::Cursor, rest),
            "4" => {
                let (index, spec) = rest.split_once(';')?;
                let index = u8::try_from(decimal(index.as_bytes())?).ok()?;
                (ColorSlot::Palette(index), spec)
            }
            _ => return None,
        };
        Some(Self {
            slot,
            color: parse_color_spec(spec)?,
        })
    }
}

/// Parses an X11 `rgb:R/G/B` or `rgba:R/G/B/A` specification (1–4 hex digits per channel; alpha ignored).
fn parse_color_spec(spec: &str) -> Option<Rgb16> {
    let (channels, count) = if let Some(rest) = spec.strip_prefix("rgb:") {
        (rest, 3)
    } else {
        (spec.strip_prefix("rgba:")?, 4)
    };
    let mut values = [0_u16; 4];
    let mut parts = channels.split('/');
    for value in values.iter_mut().take(count) {
        *value = parse_channel(parts.next()?)?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(Rgb16 {
        r: values[0],
        g: values[1],
        b: values[2],
    })
}

/// Scales 1–4 hex digits to a 16-bit channel value (`f` and `ffff` both map to `0xffff`).
fn parse_channel(digits: &str) -> Option<u16> {
    if digits.is_empty() || digits.len() > 4 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    let value = u32::from_str_radix(digits, 16).ok()?;
    let max = (1_u32 << (4 * digits.len())) - 1;
    u16::try_from((value * 65_535 + max / 2) / max).ok()
}

/// Terminal color scheme preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scheme {
    /// Dark color scheme (`1`).
    Dark,
    /// Light color scheme (`2`).
    Light,
}

impl Scheme {
    fn from_code(code: u32) -> Option<Self> {
        match code {
            1 => Some(Self::Dark),
            2 => Some(Self::Light),
            _ => None,
        }
    }
}

/// In-band terminal resize report (DEC mode 2048).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ResizeReport {
    /// Grid height in rows.
    pub rows: u32,
    /// Grid width in columns.
    pub cols: u32,
    /// Text-area height in device pixels.
    pub height_px: u32,
    /// Text-area width in device pixels.
    pub width_px: u32,
}

/// iTerm2 cell size report (`OSC 1337 ; ReportCellSize=height;width;scale ST`).
///
/// Values are stored in hundredths to preserve iTerm2's two decimal places.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CellPoints {
    /// Cell width in hundredths of a point.
    pub width: u32,
    /// Cell height in hundredths of a point.
    pub height: u32,
    /// Device pixels per point, in hundredths (`200` on a Retina display).
    pub scale: u32,
}

impl CellPoints {
    fn parse(osc: &Osc<'_>) -> Option<Self> {
        let values = osc.data.strip_prefix(b"1337;ReportCellSize=")?;
        let mut values = std::str::from_utf8(values).ok()?.split(';');
        let mut next = || {
            values
                .next()
                .and_then(hundredths)
                .filter(|&value| value > 0)
        };
        let (height, width, scale) = (next()?, next()?, next()?);
        values.next().is_none().then_some(Self {
            width,
            height,
            scale,
        })
    }
}

/// Parses a decimal with at most two fractional digits (`17`, `7.5`, `2.00`) as hundredths.
fn hundredths(text: &str) -> Option<u32> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, "00"));
    let cents = match fraction.len() {
        1 => decimal(fraction.as_bytes())? * 10,
        2 => decimal(fraction.as_bytes())?,
        _ => return None,
    };
    decimal(whole.as_bytes())?
        .checked_mul(100)?
        .checked_add(cents)
}

/// Decodes `text` as lossy UTF-8, replaces control characters with `U+FFFD`, and truncates to at
/// most `max` Unicode scalar values so untrusted terminal strings are safe to display.
#[must_use]
pub fn printable(text: &[u8], max: usize) -> String {
    String::from_utf8_lossy(text)
        .chars()
        .take(max)
        .map(|c| {
            if c.is_control() {
                char::REPLACEMENT_CHARACTER
            } else {
                c
            }
        })
        .collect()
}

#[cfg(test)]
mod tests;
