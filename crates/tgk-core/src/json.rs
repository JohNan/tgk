//! Lightweight RFC 8259 JSON parser and serializer.
//!
//! Used for structured CLI reports (such as `tg doctor --json`), web page messages, and tool
//! manifests without pulling in a full serialization framework.
//!
//! [`Json::parse`] never panics on any input and enforces a maximum nesting depth of
//! [`MAX_DEPTH`], keeping memory usage proportional to the input length.

use std::fmt;
use std::time::Duration;

/// Maximum nesting depth permitted by [`Json::parse`] for arrays and objects.
pub const MAX_DEPTH: usize = 128;

/// A JSON value. Objects preserve insertion order.
///
/// ```
/// use tgk_core::json::Json;
///
/// let report = Json::object([
///     ("terminal", Json::from("ghostty")),
///     ("cell_width", Json::from(16_u32)),
///     ("transports", Json::array(["shm", "inline"])),
/// ]);
/// assert_eq!(
///     report.to_string(),
///     r#"{"terminal":"ghostty","cell_width":16,"transports":["shm","inline"]}"#
/// );
/// ```
#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    /// JSON `null`.
    Null,
    /// JSON boolean (`true` or `false`).
    Bool(bool),
    /// Signed 64-bit integer.
    Int(i64),
    /// Unsigned 64-bit integer (used for unsigned values or integers exceeding `i64::MAX`).
    UInt(u64),
    /// Floating-point number (non-finite values serialize as `null`).
    Float(f64),
    /// JSON string.
    String(String),
    /// JSON array.
    Array(Vec<Json>),
    /// JSON object storing key-value pairs in insertion order.
    Object(Vec<(String, Json)>),
}

impl Json {
    /// Builds a [`Json::Object`] from an iterator of key-value pairs, preserving order.
    #[must_use]
    pub fn object<K: Into<String>, V: Into<Json>>(
        members: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        Self::Object(
            members
                .into_iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
        )
    }

    /// Builds a [`Json::Array`] from an iterator of values.
    #[must_use]
    pub fn array<V: Into<Json>>(values: impl IntoIterator<Item = V>) -> Self {
        Self::Array(values.into_iter().map(Into::into).collect())
    }

    /// Encodes `duration` as milliseconds rounded to the nearest microsecond.
    #[must_use]
    pub fn milliseconds(duration: Duration) -> Self {
        Self::Float((duration.as_secs_f64() * 1_000_000.0).round() / 1000.0)
    }

    /// Formats the value as pretty-printed JSON with two-space indentation.
    #[must_use]
    pub fn pretty(&self) -> String {
        let mut out = String::new();
        // Formatting into a String is infallible.
        let _ = self.write(&mut out, Some(0));
        out
    }

    fn write(&self, out: &mut dyn fmt::Write, indent: Option<usize>) -> fmt::Result {
        match self {
            Self::Bool(value) => write!(out, "{value}"),
            Self::Int(value) => write!(out, "{value}"),
            Self::UInt(value) => write!(out, "{value}"),
            Self::Float(value) if value.is_finite() => write!(out, "{value}"),
            // JSON does not support NaN or infinity.
            Self::Null | Self::Float(_) => out.write_str("null"),
            Self::String(text) => write_string(out, text),
            Self::Array(values) => {
                write_container(out, indent, '[', ']', values, |out, value, indent| {
                    value.write(out, indent)
                })
            }
            Self::Object(members) => write_container(
                out,
                indent,
                '{',
                '}',
                members,
                |out, (key, value), indent| {
                    write_string(out, key)?;
                    out.write_str(if indent.is_some() { ": " } else { ":" })?;
                    value.write(out, indent)
                },
            ),
        }
    }
}

/// Parsing and value accessors.
impl Json {
    /// Parses a single RFC 8259 JSON value from `text`, allowing surrounding whitespace.
    ///
    /// Integers without a fraction or exponent parse as [`Json::Int`] (or [`Json::UInt`] above
    /// `i64::MAX`); all other numbers parse as [`Json::Float`]. Escaped lone UTF-16 surrogates
    /// are replaced with `U+FFFD`. Object members preserve their order, including duplicate keys.
    ///
    /// ```
    /// use tgk_core::json::Json;
    ///
    /// let message = Json::parse(r#"{"type": "rendered", "size": [800, 600]}"#)?;
    /// assert_eq!(message.get("type").and_then(Json::as_str), Some("rendered"));
    /// assert_eq!(message.get("size").and_then(|size| size.at(1)?.as_u64()), Some(600));
    /// # Ok::<(), tgk_core::json::JsonError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`JsonError`] if `text` is invalid JSON, has trailing data, or exceeds
    /// [`MAX_DEPTH`].
    pub fn parse(text: &str) -> Result<Self, JsonError> {
        let mut parser = Parser {
            text,
            bytes: text.as_bytes(),
            at: 0,
        };
        parser.skip_whitespace();
        let value = parser.value(0)?;
        parser.skip_whitespace();
        if parser.at < parser.bytes.len() {
            return Err(parser.error("unexpected trailing characters"));
        }
        Ok(value)
    }

    /// Looks up `key` in a JSON object, returning the last matching entry (matching JavaScript
    /// semantics) or `None` if not an object or not present.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Self::Object(members) => members
                .iter()
                .rev()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value),
            _ => None,
        }
    }

    /// Returns element `index` if this value is a JSON array with enough elements.
    #[must_use]
    pub fn at(&self, index: usize) -> Option<&Json> {
        self.as_array()?.get(index)
    }

    /// Returns the string slice if this value is [`Json::String`].
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }

    /// Returns the boolean if this value is [`Json::Bool`].
    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        match *self {
            Self::Bool(value) => Some(value),
            _ => None,
        }
    }

    /// Returns the numeric value as `f64` (rounding integers to the nearest `f64`), or `None`
    /// for non-numbers.
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "callers explicitly request conversion to the nearest f64"
    )]
    pub fn as_f64(&self) -> Option<f64> {
        match *self {
            Self::Int(value) => Some(value as f64),
            Self::UInt(value) => Some(value as f64),
            Self::Float(value) => Some(value),
            _ => None,
        }
    }

    /// Returns the value as `u64` if it is a non-negative integer that fits in `u64`.
    #[must_use]
    pub fn as_u64(&self) -> Option<u64> {
        match *self {
            Self::Int(value) => u64::try_from(value).ok(),
            Self::UInt(value) => Some(value),
            _ => None,
        }
    }

    /// Returns the value as `i64` if it is an integer that fits in `i64`.
    #[must_use]
    pub fn as_i64(&self) -> Option<i64> {
        match *self {
            Self::Int(value) => Some(value),
            Self::UInt(value) => i64::try_from(value).ok(),
            _ => None,
        }
    }

    /// Returns the element slice if this value is [`Json::Array`].
    #[must_use]
    pub fn as_array(&self) -> Option<&[Json]> {
        match self {
            Self::Array(values) => Some(values),
            _ => None,
        }
    }

    /// Returns the member slice in insertion order if this value is [`Json::Object`].
    #[must_use]
    pub fn as_object(&self) -> Option<&[(String, Json)]> {
        match self {
            Self::Object(members) => Some(members),
            _ => None,
        }
    }
}

/// Error returned when parsing invalid JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct JsonError {
    offset: usize,
    expected: &'static str,
}

impl JsonError {
    /// Byte offset in the input where parsing failed.
    #[must_use]
    pub fn offset(&self) -> usize {
        self.offset
    }
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid JSON at byte {}: {}", self.offset, self.expected)
    }
}

impl std::error::Error for JsonError {}

struct Parser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn error(&self, expected: &'static str) -> JsonError {
        JsonError {
            offset: self.at,
            expected,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn expect(&mut self, literal: &'static [u8], expected: &'static str) -> Result<(), JsonError> {
        if self.bytes[self.at..].starts_with(literal) {
            self.at += literal.len();
            Ok(())
        } else {
            Err(self.error(expected))
        }
    }

    fn value(&mut self, depth: usize) -> Result<Json, JsonError> {
        match self.peek() {
            Some(b'{') => self.object(depth),
            Some(b'[') => self.array(depth),
            Some(b'"') => self.string().map(Json::String),
            Some(b't') => self
                .expect(b"true", "expected `true`")
                .map(|()| Json::Bool(true)),
            Some(b'f') => self
                .expect(b"false", "expected `false`")
                .map(|()| Json::Bool(false)),
            Some(b'n') => self.expect(b"null", "expected `null`").map(|()| Json::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => Err(self.error("expected a value")),
        }
    }

    fn deeper(&self, depth: usize) -> Result<usize, JsonError> {
        if depth >= MAX_DEPTH {
            Err(self.error("maximum nesting depth exceeded"))
        } else {
            Ok(depth + 1)
        }
    }

    fn array(&mut self, depth: usize) -> Result<Json, JsonError> {
        let depth = self.deeper(depth)?;
        self.at += 1;
        let mut values = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b']') {
            self.at += 1;
            return Ok(Json::Array(values));
        }
        loop {
            self.skip_whitespace();
            values.push(self.value(depth)?);
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b']') => {
                    self.at += 1;
                    return Ok(Json::Array(values));
                }
                _ => return Err(self.error("expected `,` or `]`")),
            }
        }
    }

    fn object(&mut self, depth: usize) -> Result<Json, JsonError> {
        let depth = self.deeper(depth)?;
        self.at += 1;
        let mut members = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b'}') {
            self.at += 1;
            return Ok(Json::Object(members));
        }
        loop {
            self.skip_whitespace();
            if self.peek() != Some(b'"') {
                return Err(self.error("expected object key"));
            }
            let name = self.string()?;
            self.skip_whitespace();
            self.expect(b":", "expected `:`")?;
            self.skip_whitespace();
            let value = self.value(depth)?;
            members.push((name, value));
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b'}') => {
                    self.at += 1;
                    return Ok(Json::Object(members));
                }
                _ => return Err(self.error("expected `,` or `}`")),
            }
        }
    }

    fn string(&mut self) -> Result<String, JsonError> {
        self.at += 1;
        let mut text = String::new();
        loop {
            // Copy contiguous unescaped spans in bulk; stopping characters are all ASCII so
            // `end` is guaranteed to lie on a UTF-8 character boundary.
            let run = self.bytes[self.at..]
                .iter()
                .position(|&byte| byte == b'"' || byte == b'\\' || byte < 0x20)
                .ok_or(JsonError {
                    offset: self.bytes.len(),
                    expected: "unterminated string",
                })?;
            let end = self.at + run;
            text.push_str(self.text.get(self.at..end).unwrap_or_default());
            self.at = end;
            match self.bytes[self.at] {
                b'"' => {
                    self.at += 1;
                    return Ok(text);
                }
                b'\\' => {
                    self.at += 1;
                    self.escape(&mut text)?;
                }
                _ => return Err(self.error("unescaped control character in string")),
            }
        }
    }

    fn escape(&mut self, text: &mut String) -> Result<(), JsonError> {
        let character = match self.peek() {
            Some(b'"') => '"',
            Some(b'\\') => '\\',
            Some(b'/') => '/',
            Some(b'b') => '\u{8}',
            Some(b'f') => '\u{c}',
            Some(b'n') => '\n',
            Some(b'r') => '\r',
            Some(b't') => '\t',
            Some(b'u') => {
                self.at += 1;
                let unit = self.hex4()?;
                text.push(self.code_point(unit)?);
                return Ok(());
            }
            _ => return Err(self.error("invalid escape sequence")),
        };
        self.at += 1;
        text.push(character);
        Ok(())
    }

    /// Decodes a `\uXXXX` UTF-16 code unit, pairing high+low surrogates and replacing lone
    /// surrogates with U+FFFD.
    fn code_point(&mut self, unit: u16) -> Result<char, JsonError> {
        if (0xd800..0xdc00).contains(&unit) && self.bytes[self.at..].starts_with(b"\\u") {
            let resume = self.at;
            self.at += 2;
            let low = self.hex4()?;
            if (0xdc00..0xe000).contains(&low) {
                let high = u32::from(unit - 0xd800);
                let low = u32::from(low - 0xdc00);
                return Ok(char::from_u32(0x10000 + (high << 10) + low).unwrap_or('\u{fffd}'));
            }
            // Not a low surrogate; rewind so the second \u escape is parsed on its own.
            self.at = resume;
        }
        Ok(char::from_u32(u32::from(unit)).unwrap_or('\u{fffd}'))
    }

    fn hex4(&mut self) -> Result<u16, JsonError> {
        let digits = self
            .bytes
            .get(self.at..self.at + 4)
            .ok_or_else(|| self.error("expected 4 hex digits"))?;
        let mut value = 0_u16;
        for &digit in digits {
            let nibble = char::from(digit)
                .to_digit(16)
                .ok_or_else(|| self.error("expected 4 hex digits"))?;
            value = (value << 4) | u16::try_from(nibble).unwrap_or(0);
        }
        self.at += 4;
        Ok(value)
    }

    fn number(&mut self) -> Result<Json, JsonError> {
        let start = self.at;
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        match self.peek() {
            Some(b'0') => self.at += 1,
            Some(b'1'..=b'9') => self.digits(),
            _ => return Err(self.error("expected a digit")),
        }
        let mut integer = true;
        if self.peek() == Some(b'.') {
            integer = false;
            self.at += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.error("expected a digit"));
            }
            self.digits();
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            integer = false;
            self.at += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.error("expected a digit"));
            }
            self.digits();
        }
        let text = self.text.get(start..self.at).unwrap_or_default();
        if integer {
            if let Ok(value) = text.parse::<i64>() {
                return Ok(Json::Int(value));
            }
            if let Ok(value) = text.parse::<u64>() {
                return Ok(Json::UInt(value));
            }
        }
        match text.parse::<f64>() {
            Ok(value) if value.is_finite() => Ok(Json::Float(value)),
            _ => Err(JsonError {
                offset: start,
                expected: "number out of f64 range",
            }),
        }
    }

    fn digits(&mut self) {
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.at += 1;
        }
    }
}

fn write_container<T>(
    out: &mut dyn fmt::Write,
    indent: Option<usize>,
    open: char,
    close: char,
    items: &[T],
    mut write_item: impl FnMut(&mut dyn fmt::Write, &T, Option<usize>) -> fmt::Result,
) -> fmt::Result {
    out.write_char(open)?;
    if items.is_empty() {
        return out.write_char(close);
    }
    let inner = indent.map(|depth| depth + 1);
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            out.write_char(',')?;
        }
        if let Some(depth) = inner {
            newline(out, depth)?;
        }
        write_item(out, item, inner)?;
    }
    if let Some(depth) = indent {
        newline(out, depth)?;
    }
    out.write_char(close)
}

fn newline(out: &mut dyn fmt::Write, depth: usize) -> fmt::Result {
    out.write_char('\n')?;
    for _ in 0..depth {
        out.write_str("  ")?;
    }
    Ok(())
}

/// Writes `text` as an RFC 8259 JSON string, copying unescaped spans in bulk for speed on
/// large payloads (like base64 image data).
fn write_string(out: &mut dyn fmt::Write, text: &str) -> fmt::Result {
    out.write_char('"')?;
    let mut run = 0;
    // Escaped bytes are all ASCII (< 0x80), so they never appear inside multi-byte UTF-8 sequences.
    for (at, &byte) in text.as_bytes().iter().enumerate() {
        let escape = match byte {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0x08 => "\\b",
            0x0c => "\\f",
            ..0x20 => "",
            _ => continue,
        };
        out.write_str(&text[run..at])?;
        if escape.is_empty() {
            write!(out, "\\u{byte:04x}")?;
        } else {
            out.write_str(escape)?;
        }
        run = at + 1;
    }
    out.write_str(&text[run..])?;
    out.write_char('"')
}

impl fmt::Display for Json {
    /// Formats as compact JSON without whitespace.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write(f, None)
    }
}

impl From<bool> for Json {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<&str> for Json {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<String> for Json {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<f64> for Json {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

impl From<f32> for Json {
    fn from(value: f32) -> Self {
        Self::Float(value.into())
    }
}

macro_rules! from_integers {
    ($variant:ident: $($integer:ty),+) => {
        $(
            impl From<$integer> for Json {
                fn from(value: $integer) -> Self {
                    Self::$variant(value.into())
                }
            }
        )+
    };
}

from_integers!(Int: i8, i16, i32, i64);
from_integers!(UInt: u8, u16, u32, u64);

impl<T: Into<Json>> From<Option<T>> for Json {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Null, Into::into)
    }
}

impl<T: Into<Json>> From<Vec<T>> for Json {
    fn from(values: Vec<T>) -> Self {
        Self::array(values)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_rng::Rng;

    #[test]
    fn scalars() {
        assert_eq!(Json::Null.to_string(), "null");
        assert_eq!(Json::from(true).to_string(), "true");
        assert_eq!(Json::from(-5_i32).to_string(), "-5");
        assert_eq!(Json::from(u64::MAX).to_string(), "18446744073709551615");
        assert_eq!(Json::from(1.5_f64).to_string(), "1.5");
        assert_eq!(Json::from(2.0_f32).to_string(), "2");
        assert_eq!(Json::from(f64::NAN).to_string(), "null");
        assert_eq!(Json::from(f64::INFINITY).to_string(), "null");
        assert_eq!(Json::from(None::<u8>).to_string(), "null");
        assert_eq!(Json::from(Some("x")).to_string(), "\"x\"");
    }

    #[test]
    fn strings_are_escaped() {
        assert_eq!(
            Json::from("a\"b\\c\nd\re\tf\u{8}\u{c}\u{1}\u{1f}é\u{10EEEE}").to_string(),
            "\"a\\\"b\\\\c\\nd\\re\\tf\\b\\f\\u0001\\u001fé\u{10EEEE}\""
        );
        // Escapes at either end, side by side, and none at all.
        assert_eq!(Json::from("\"é\n\n").to_string(), "\"\\\"é\\n\\n\"");
        assert_eq!(Json::from("plain é").to_string(), "\"plain é\"");
        assert_eq!(Json::from("").to_string(), "\"\"");
    }

    #[test]
    fn containers() {
        let value = Json::object([
            ("empty_array", Json::array(Vec::<Json>::new())),
            ("empty_object", Json::Object(Vec::new())),
            ("list", Json::from(vec![1_u8, 2])),
            ("nested", Json::object([("key", "value")])),
        ]);
        assert_eq!(
            value.to_string(),
            r#"{"empty_array":[],"empty_object":{},"list":[1,2],"nested":{"key":"value"}}"#
        );
        assert_eq!(
            value.pretty(),
            "{\n  \"empty_array\": [],\n  \"empty_object\": {},\n  \"list\": [\n    1,\n    2\n  ],\n  \
             \"nested\": {\n    \"key\": \"value\"\n  }\n}"
        );
    }

    #[test]
    fn parses_every_kind_of_value() {
        let parsed = Json::parse(
            " {\"a\": [1, -2, 3.5, 1e3, -0.25E-2, true, false, null], \"b\": {}, \"c\": [],\n\t\"d\": \"x\\\"y\\\\\\/\\b\\f\\n\\r\\t\\u00e9\"} ",
        )
        .unwrap();
        assert_eq!(
            parsed,
            Json::object([
                (
                    "a",
                    Json::Array(vec![
                        Json::Int(1),
                        Json::Int(-2),
                        Json::Float(3.5),
                        Json::Float(1000.0),
                        Json::Float(-0.0025),
                        Json::Bool(true),
                        Json::Bool(false),
                        Json::Null,
                    ])
                ),
                ("b", Json::Object(Vec::new())),
                ("c", Json::Array(Vec::new())),
                ("d", Json::from("x\"y\\/\u{8}\u{c}\n\r\té")),
            ])
        );
        assert_eq!(
            Json::parse("18446744073709551615"),
            Ok(Json::UInt(u64::MAX))
        );
        assert_eq!(Json::parse("-9223372036854775808"), Ok(Json::Int(i64::MIN)));
        // Beyond both integer types, an integer is the nearest double.
        assert_eq!(
            Json::parse("18446744073709551616"),
            Ok(Json::Float(18_446_744_073_709_551_616.0))
        );
        assert_eq!(Json::parse("\"\u{1F600}\""), Ok(Json::from("\u{1F600}")));
    }

    #[test]
    fn surrogates_pair_up_and_lone_ones_are_replaced() {
        assert_eq!(
            Json::parse(r#""\ud83d\ude00""#),
            Ok(Json::from("\u{1F600}"))
        );
        assert_eq!(Json::parse(r#""\ud83d""#), Ok(Json::from("\u{fffd}")));
        assert_eq!(Json::parse(r#""\ude00x""#), Ok(Json::from("\u{fffd}x")));
        // A high surrogate followed by an escape that is not a low one: both stand alone.
        assert_eq!(
            Json::parse(r#""\ud83d\u0041""#),
            Ok(Json::from("\u{fffd}A"))
        );
        assert_eq!(
            Json::parse(r#""\ud83d\ud83d\ude00""#),
            Ok(Json::from("\u{fffd}\u{1F600}"))
        );
    }

    #[test]
    fn invalid_text_is_refused_with_its_position() {
        for (text, offset) in [
            ("", 0),
            ("   ", 3),
            ("[1,]", 3),
            ("[1 2]", 3),
            ("{\"a\" 1}", 5),
            ("{\"a\":1,}", 7),
            ("{1:2}", 1),
            ("01", 1),
            ("-", 1),
            ("1.", 2),
            ("1e", 2),
            ("+1", 0),
            (".5", 0),
            ("1e400", 0),
            ("tru", 0),
            ("nul", 0),
            ("\"abc", 4),
            ("\"a\nb\"", 2),
            ("\"\\x\"", 2),
            ("\"\\u12g4\"", 3),
            ("\"\\u12\"", 3),
            ("[] []", 3),
            ("{\"a\":1}}", 7),
        ] {
            let error = Json::parse(text).unwrap_err();
            assert_eq!(error.offset(), offset, "{text:?}: {error}");
        }
        assert_eq!(
            Json::parse("[1,]").unwrap_err().to_string(),
            "invalid JSON at byte 3: expected a value"
        );
    }

    #[test]
    fn nesting_is_bounded() {
        let deepest = "[".repeat(MAX_DEPTH) + &"]".repeat(MAX_DEPTH);
        assert!(Json::parse(&deepest).is_ok());
        let deeper = "[".repeat(MAX_DEPTH + 1) + &"]".repeat(MAX_DEPTH + 1);
        assert_eq!(Json::parse(&deeper).unwrap_err().offset(), MAX_DEPTH);
        // Far deeper than the stack could take if the limit were missing.
        let abyss = "{\"a\":".repeat(100_000);
        assert!(Json::parse(&abyss).is_err());
    }

    #[test]
    fn accessors_read_values() {
        let value = Json::parse(
            r#"{"n": 7, "n": 8, "f": 1.5, "neg": -1, "s": "x", "t": true, "l": [null]}"#,
        )
        .unwrap();
        // The last of duplicate members wins, as in JavaScript.
        assert_eq!(value.get("n").and_then(Json::as_u64), Some(8));
        assert_eq!(value.get("f").and_then(Json::as_f64), Some(1.5));
        assert_eq!(value.get("f").and_then(Json::as_u64), None);
        assert_eq!(value.get("neg").and_then(Json::as_u64), None);
        assert_eq!(value.get("neg").and_then(Json::as_i64), Some(-1));
        assert_eq!(value.get("s").and_then(Json::as_str), Some("x"));
        assert_eq!(value.get("t").and_then(Json::as_bool), Some(true));
        assert_eq!(value.get("l").and_then(|l| l.at(0)), Some(&Json::Null));
        assert_eq!(value.get("l").and_then(|l| l.at(1)), None);
        assert_eq!(value.get("missing"), None);
        assert_eq!(value.as_object().map(<[_]>::len), Some(7));
        assert_eq!(Json::from(1_u8).get("n"), None);
        assert_eq!(Json::UInt(u64::MAX).as_i64(), None);
    }

    #[test]
    fn written_values_read_back() {
        let value = Json::object([
            (
                "text",
                Json::from("quote \" slash \\ newline \n control \u{1} é \u{1F600}"),
            ),
            (
                "numbers",
                Json::array([Json::Int(-3), Json::UInt(u64::MAX), Json::Float(0.125)]),
            ),
            ("nested", Json::object([("empty", Json::Array(Vec::new()))])),
            ("null", Json::Null),
        ]);
        assert_eq!(Json::parse(&value.to_string()), Ok(value.clone()));
        assert_eq!(Json::parse(&value.pretty()), Ok(value));
    }

    #[test]
    fn arbitrary_text_never_panics() {
        let mut rng = Rng::new(7);
        let alphabet = b"{}[]\":,.-+eE0123456789 \\u\\\"truefalsn\n\xc3\xa9";
        for _ in 0..20_000 {
            let len = rng.index(24);
            let bytes: Vec<u8> = (0..len)
                .map(|_| alphabet[rng.index(alphabet.len())])
                .collect();
            if let Ok(text) = std::str::from_utf8(&bytes) {
                let _ = Json::parse(text);
            }
        }
    }
}
