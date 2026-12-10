//! Unicode placeholders for rendering images via ordinary terminal text.
//!
//! A virtual placement ([`Placement::virtual_placement`](crate::kitty::Placement::virtual_placement))
//! displays an image wherever matching placeholder cells appear. Each cell uses `U+10EEEE` with
//! a 24-bit foreground color encoding the lower 24 bits of the image id, combining diacritics for
//! the row, column, and high byte of the image id, and an optional underline color for the
//! placement id. Because they are regular text cells, placeholders survive multiplexers like tmux
//! and full-screen TUI redraws.
//!
//! [`Writer`] emits the minimal diacritics allowed by the protocol's inference rules: the first
//! cell of a row carries the row diacritic (plus column and high-byte diacritics when needed),
//! and subsequent cells emit bare `U+10EEEE` characters that the terminal infers as consecutive
//! columns.
//!
//! ```
//! use tgk_protocol::kitty::ImageId;
//! use tgk_protocol::placeholder::Writer;
//!
//! let writer = Writer::new(ImageId::new(42).unwrap(), 3, 2).unwrap();
//! let mut row = Vec::new();
//! writer.write_row(1, &mut row);
//! assert_eq!(
//!     String::from_utf8(row).unwrap(),
//!     "\x1b[38;2;0;0;42m\u{10EEEE}\u{030D}\u{10EEEE}\u{10EEEE}\x1b[39m"
//! );
//! ```

mod diacritics;

use std::ops::Range;

use self::diacritics::DIACRITICS;
use crate::encode::push_decimal;
use crate::kitty::{ImageId, PlacementId};

/// Unicode placeholder character (`U+10EEEE`).
pub const PLACEHOLDER: char = '\u{10EEEE}';

/// Highest index representable by the Kitty placeholder diacritic table (297 entries, `0..=296`).
pub const MAX_DIACRITIC_VALUE: u16 = 296;

/// Returns the combining diacritic encoding `value`, or `None` if it exceeds [`MAX_DIACRITIC_VALUE`].
#[must_use]
pub fn diacritic(value: u16) -> Option<char> {
    DIACRITICS.get(usize::from(value)).copied()
}

/// Decodes a placeholder combining diacritic back to its numeric index, or `None` if unrecognized.
#[must_use]
pub fn diacritic_value(diacritic: char) -> Option<u16> {
    let index = DIACRITICS.binary_search(&diacritic).ok()?;
    u16::try_from(index).ok()
}

/// Generates Unicode placeholder rows for a virtual image placement.
///
/// Each row sets and resets its own SGR colors so rows are self-contained regardless of where
/// they are printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Writer {
    image: ImageId,
    placement: Option<PlacementId>,
    cols: u16,
    rows: u16,
}

impl Writer {
    /// Creates a writer for a `cols` × `rows` virtual placement of `image`.
    ///
    /// Returns `None` if `rows` exceeds 297 (the maximum addressable by diacritics).
    #[must_use]
    pub fn new(image: ImageId, cols: u16, rows: u16) -> Option<Self> {
        (rows <= MAX_DIACRITIC_VALUE + 1).then_some(Self {
            image,
            placement: None,
            cols,
            rows,
        })
    }

    /// Encodes a specific [`PlacementId`] in the SGR underline color.
    ///
    /// Returns `None` if the id does not fit in 24 bits.
    #[must_use]
    pub fn placement(mut self, placement: PlacementId) -> Option<Self> {
        (placement.get() < 1 << 24).then(|| {
            self.placement = Some(placement);
            self
        })
    }

    /// Returns the placement height in rows.
    #[must_use]
    pub fn rows(&self) -> u16 {
        self.rows
    }

    /// Returns the placement width in columns.
    #[must_use]
    pub fn cols(&self) -> u16 {
        self.cols
    }

    /// Appends a single zero-based `row` (including SGR color setup and reset) to `out`.
    ///
    /// Does nothing if `row` is out of bounds or `cols == 0`.
    pub fn write_row(&self, row: u16, out: &mut Vec<u8>) {
        self.write_cells(row, 0..self.cols, out);
    }

    /// Appends a horizontal slice `cols` of zero-based `row` to `out`, useful for repairing
    /// cells previously covered by an overlay or dialog.
    ///
    /// Does nothing if `row` is out of bounds, the range is empty, or `cols.start` exceeds
    /// [`MAX_DIACRITIC_VALUE`].
    pub fn write_cells(&self, row: u16, cols: Range<u16>, out: &mut Vec<u8>) {
        let end = cols.end.min(self.cols);
        if row >= self.rows || cols.start >= end || cols.start > MAX_DIACRITIC_VALUE {
            return;
        }
        let [high, red, green, blue] = self.image.get().to_be_bytes();
        sgr_color(out, 38, [red, green, blue]);
        if let Some(placement) = self.placement {
            let [_, red, green, blue] = placement.get().to_be_bytes();
            sgr_color(out, 58, [red, green, blue]);
        }
        push_char(out, PLACEHOLDER);
        // Diacritics are positional: row, column, then high id byte. Omit column/high-byte when
        // they can be inferred; subsequent bare placeholders advance the column automatically.
        push_char(out, DIACRITICS[usize::from(row)]);
        if cols.start != 0 || high != 0 {
            push_char(out, DIACRITICS[usize::from(cols.start)]);
        }
        if high != 0 {
            push_char(out, DIACRITICS[usize::from(high)]);
        }
        for _ in cols.start + 1..end {
            push_char(out, PLACEHOLDER);
        }
        out.extend_from_slice(b"\x1b[39");
        if self.placement.is_some() {
            out.extend_from_slice(b";59");
        }
        out.push(b'm');
    }

    /// Appends all rows to `out`, separated by `separator` (for example `b"\r\n"`).
    pub fn write_rows(&self, separator: &[u8], out: &mut Vec<u8>) {
        for row in 0..self.rows {
            if row > 0 {
                out.extend_from_slice(separator);
            }
            self.write_row(row, out);
        }
    }
}

fn sgr_color(out: &mut Vec<u8>, selector: u8, [red, green, blue]: [u8; 3]) {
    out.extend_from_slice(b"\x1b[");
    push_decimal(out, u64::from(selector));
    out.extend_from_slice(b";2");
    for channel in [red, green, blue] {
        out.push(b';');
        push_decimal(out, u64::from(channel));
    }
    out.push(b'm');
}

fn push_char(out: &mut Vec<u8>, c: char) {
    let mut buffer = [0; 4];
    out.extend_from_slice(c.encode_utf8(&mut buffer).as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{Parser, Token};

    fn image(id: u32) -> ImageId {
        ImageId::new(id).unwrap()
    }

    #[test]
    fn the_table_is_the_published_list() {
        assert_eq!(DIACRITICS.len(), 297);
        assert_eq!(diacritic(0), Some('\u{0305}'));
        assert_eq!(diacritic(1), Some('\u{030D}'));
        assert_eq!(diacritic(2), Some('\u{030E}'));
        assert_eq!(diacritic(296), Some('\u{1D244}'));
        assert_eq!(diacritic(297), None);
        assert!(DIACRITICS.windows(2).all(|pair| pair[0] < pair[1]));
        for value in 0..=MAX_DIACRITIC_VALUE {
            assert_eq!(diacritic_value(diacritic(value).unwrap()), Some(value));
        }
        assert_eq!(diacritic_value('a'), None);
        assert_eq!(diacritic_value(PLACEHOLDER), None);
    }

    #[test]
    fn rows_carry_only_the_diacritics_that_cannot_be_inferred() {
        // The specification's 2×3 example uses image id 42 in the 256-color palette; true
        // color encodes the same id.
        let writer = Writer::new(image(42), 3, 2).unwrap();
        let mut text = Vec::new();
        writer.write_rows(b"\r\n", &mut text);
        assert_eq!(
            String::from_utf8(text).unwrap(),
            "\x1b[38;2;0;0;42m\u{10EEEE}\u{0305}\u{10EEEE}\u{10EEEE}\x1b[39m\r\n\
             \x1b[38;2;0;0;42m\u{10EEEE}\u{030D}\u{10EEEE}\u{10EEEE}\x1b[39m"
        );
    }

    #[test]
    fn high_bytes_and_placements() {
        // The specification's example of id 33554474 = 42 + (2 << 24).
        let writer = Writer::new(image(42 + (2 << 24)), 2, 1)
            .unwrap()
            .placement(PlacementId::new(0x0001_0203).unwrap())
            .unwrap();
        let mut row = Vec::new();
        writer.write_row(0, &mut row);
        assert_eq!(
            String::from_utf8(row).unwrap(),
            "\x1b[38;2;0;0;42m\x1b[58;2;1;2;3m\u{10EEEE}\u{0305}\u{0305}\u{030E}\u{10EEEE}\x1b[39;59m"
        );
        let full = image(0xff12_3456);
        let mut row = Vec::new();
        Writer::new(full, 1, 1).unwrap().write_row(0, &mut row);
        assert_eq!(
            String::from_utf8(row).unwrap(),
            format!(
                "\x1b[38;2;18;52;86m\u{10EEEE}\u{0305}\u{0305}{}\x1b[39m",
                diacritic(255).unwrap()
            )
        );
    }

    #[test]
    fn limits() {
        assert!(Writer::new(image(1), 1, 297).is_some());
        assert!(Writer::new(image(1), 1, 298).is_none());
        let writer = Writer::new(image(1), 4, 2).unwrap();
        assert!(
            writer
                .placement(PlacementId::new(1 << 24).unwrap())
                .is_none()
        );
        assert_eq!((writer.cols(), writer.rows()), (4, 2));
        let mut out = Vec::new();
        writer.write_row(2, &mut out);
        Writer::new(image(1), 0, 2).unwrap().write_row(0, &mut out);
        assert_eq!(out, b"");
    }

    #[test]
    fn cells_from_a_column_carry_it() {
        let writer = Writer::new(image(42), 6, 2).unwrap();
        let mut out = Vec::new();
        writer.write_cells(1, 2..4, &mut out);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\x1b[38;2;0;0;42m\u{10EEEE}\u{030D}\u{030E}\u{10EEEE}\x1b[39m"
        );
        let mut whole = Vec::new();
        writer.write_cells(0, 0..100, &mut whole);
        let mut row = Vec::new();
        writer.write_row(0, &mut row);
        assert_eq!(whole, row, "clipped to the placement");
        let mut none = Vec::new();
        writer.write_cells(2, 0..1, &mut none);
        writer.write_cells(0, 6..7, &mut none);
        writer.write_cells(0, 3..3, &mut none);
        assert_eq!(none, b"");
        let wide = Writer::new(image(1), 400, 1).unwrap();
        wide.write_cells(0, 297..300, &mut none);
        assert_eq!(none, b"", "no diacritic numbers column 297");
        wide.write_cells(0, 296..298, &mut none);
        let text = String::from_utf8(none).unwrap();
        assert!(text.contains(diacritic(296).unwrap()), "{text:?}");
    }

    #[test]
    fn the_last_row_has_its_own_diacritic() {
        let writer = Writer::new(image(7), 1, 297).unwrap();
        let mut out = Vec::new();
        writer.write_row(296, &mut out);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(&format!("{PLACEHOLDER}{}", diacritic(296).unwrap())));
    }

    #[test]
    fn rows_are_plain_text_between_two_sgr_sequences() {
        let writer = Writer::new(image(0x0102_0304), 5, 3).unwrap();
        let mut out = Vec::new();
        writer.write_rows(b"\r\n", &mut out);
        let mut chars = 0;
        let mut sequences = 0;
        let mut parser = Parser::new();
        parser.advance(&out, |token| match token {
            Token::Char(_) => chars += 1,
            Token::Csi(csi) => {
                assert_eq!(csi.final_byte, b'm');
                sequences += 1;
            }
            Token::Control(b'\r' | b'\n') => {}
            other => panic!("{other:?}"),
        });
        // Per row: five placeholders and three diacritics; two SGR sequences.
        assert_eq!((chars, sequences), (3 * 8, 3 * 2));
        assert_eq!(parser.stats().malformed, 0);
    }
}
