//! Text-cell overlay layer for UI chrome and incremental diffing to ANSI escape sequences.

use tgk_core::{CellPos, CellRect, GridSize, Rgba8};
use tgk_protocol::placeholder;
use tgk_protocol::sequence::{self, TextAttributes};

/// Colors and text attributes for terminal cells in a [`TextLayer`](crate::TextLayer).
///
/// By default, cells use the terminal's foreground and background colors with no attributes.
/// Customize styles by chaining builder methods:
///
/// ```
/// use tgk::{Rgba8, TextStyle};
///
/// let heading = TextStyle::new().fg(Rgba8::opaque(0xf3, 0xf5, 0xf8)).bold();
/// let done = TextStyle::new().dim().strikethrough();
/// # let _ = (heading, done);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct TextStyle {
    /// Foreground color, or `None` for the terminal's default.
    pub fg: Option<Rgba8>,
    /// Background color, or `None` for the terminal's default.
    ///
    /// Graphics surfaces placed behind text show through cells with the default background; an
    /// explicit background covers them.
    pub bg: Option<Rgba8>,
    /// Text attributes such as bold, dim, italic, and underline.
    pub attributes: TextAttributes,
}

impl TextStyle {
    /// Returns the terminal's default style (no explicit colors or attributes).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            fg: None,
            bg: None,
            attributes: TextAttributes::NONE,
        }
    }

    /// Creates a style with explicit foreground and background colors.
    pub(crate) const fn colors(fg: Rgba8, bg: Rgba8) -> Self {
        Self::new().fg(fg).bg(bg)
    }

    /// Sets the foreground color.
    #[must_use]
    pub const fn fg(mut self, color: Rgba8) -> Self {
        self.fg = Some(color);
        self
    }

    /// Sets the background color, covering any graphics surface beneath the text.
    #[must_use]
    pub const fn bg(mut self, color: Rgba8) -> Self {
        self.bg = Some(color);
        self
    }

    /// Adds `attributes` to this style.
    #[must_use]
    pub const fn with(mut self, attributes: TextAttributes) -> Self {
        self.attributes = self.attributes.union(attributes);
        self
    }

    /// Makes the text bold.
    #[must_use]
    pub const fn bold(self) -> Self {
        self.with(TextAttributes::BOLD)
    }

    /// Makes the text faint.
    #[must_use]
    pub const fn dim(self) -> Self {
        self.with(TextAttributes::DIM)
    }

    /// Makes the text italic.
    #[must_use]
    pub const fn italic(self) -> Self {
        self.with(TextAttributes::ITALIC)
    }

    /// Underlines the text.
    #[must_use]
    pub const fn underline(self) -> Self {
        self.with(TextAttributes::UNDERLINE)
    }

    /// Crosses out the text.
    #[must_use]
    pub const fn strikethrough(self) -> Self {
        self.with(TextAttributes::STRIKETHROUGH)
    }

    /// Swaps the foreground and background colors.
    #[must_use]
    pub const fn reverse(self) -> Self {
        self.with(TextAttributes::REVERSE)
    }
}

/// A single styled character cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Cell {
    /// Character to display, or [`WIDE_TAIL`] for the trailing cell of a double-width character.
    pub(crate) ch: char,
    pub(crate) style: TextStyle,
}

/// Sentinel stored in the second cell of a double-width character.
const WIDE_TAIL: char = '\0';

/// Default unstyled space cell used to erase previously drawn chrome.
const BLANK: Cell = Cell {
    ch: ' ',
    style: TextStyle::new(),
};

/// Sentinel cell stored in the shown layer for a cell whose on-screen content is unknown, so the
/// next update rewrites it.
///
/// It holds a control character. Layers never store control characters from text or fills because
/// [`printable`] turns them into `?`; the only control character a layer stores is [`WIDE_TAIL`],
/// which tgk sets itself for the second half of a wide character. Because `UNKNOWN` uses a
/// different control character, it never matches a real cell.
const UNKNOWN: Cell = Cell {
    ch: '\u{1}',
    style: TextStyle::new(),
};

/// A 2D grid of optional chrome cells.
///
/// `None` leaves the cell transparent so underlying graphics surfaces or terminal content show
/// through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Layer {
    size: GridSize,
    cells: Vec<Option<Cell>>,
}

impl Layer {
    pub(crate) fn new(size: GridSize) -> Self {
        Self {
            size,
            cells: vec![None; area(size)],
        }
    }

    pub(crate) fn size(&self) -> GridSize {
        self.size
    }

    /// Clears all cells to transparent (`None`).
    pub(crate) fn clear(&mut self) {
        self.cells.fill(None);
    }

    /// Marks every cell as unknown so the next update rewrites the entire layer.
    pub(crate) fn forget(&mut self) {
        self.cells.fill(Some(UNKNOWN));
    }

    /// Resizes the layer, preserving existing cells that remain in bounds.
    pub(crate) fn resize(&mut self, size: GridSize) {
        if size == self.size {
            return;
        }
        let mut cells = vec![None; area(size)];
        let cols = usize::from(size.cols.min(self.size.cols));
        for row in 0..usize::from(size.rows.min(self.size.rows)) {
            let from = row * usize::from(self.size.cols);
            let to = row * usize::from(size.cols);
            cells[to..to + cols].copy_from_slice(&self.cells[from..from + cols]);
        }
        self.size = size;
        self.cells = cells;
    }

    fn index(&self, col: u16, row: u16) -> Option<usize> {
        (col < self.size.cols && row < self.size.rows)
            .then(|| usize::from(row) * usize::from(self.size.cols) + usize::from(col))
    }

    pub(crate) fn cell(&self, col: u16, row: u16) -> Option<Cell> {
        self.index(col, row).and_then(|index| self.cells[index])
    }

    /// Returns `row` as a trimmed string (transparent cells become spaces).
    #[cfg(test)]
    pub(crate) fn row_text(&self, row: u16) -> String {
        (0..self.size.cols)
            .map(|col| self.cell(col, row).map_or(' ', |cell| cell.ch))
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    /// Returns `true` if the chrome draws a visible cell at `at`.
    pub(crate) fn shows(&self, at: CellPos) -> bool {
        self.cell(at.col, at.row).is_some_and(|cell| cell != BLANK)
    }

    /// Breaks up a double-width character if `(col, row)` is one of its halves, replacing the
    /// orphaned half with a space just as terminals do.
    fn split(&mut self, col: u16, row: u16) {
        let Some(old) = self.cell(col, row) else {
            return;
        };
        let other = if old.ch == WIDE_TAIL {
            col.checked_sub(1)
        } else if width(old.ch) == 2 {
            Some(col + 1)
        } else {
            None
        };
        if let Some(index) = other.and_then(|other| self.index(other, row))
            && let Some(cell) = self.cells[index]
        {
            self.cells[index] = Some(Cell {
                ch: ' ',
                style: cell.style,
            });
        }
    }

    fn set(&mut self, col: u16, row: u16, cell: Cell) {
        self.split(col, row);
        if let Some(index) = self.index(col, row) {
            self.cells[index] = Some(cell);
        }
    }

    /// Sets a cell directly without wide-character splitting (used when tracking `shown`).
    fn set_raw(&mut self, col: u16, row: u16, cell: Option<Cell>) {
        if let Some(index) = self.index(col, row) {
            self.cells[index] = cell;
        }
    }

    /// Fills `cols` cells starting at `(col, row)` with `ch` in `style`. Control characters fill
    /// as `?`.
    pub(crate) fn fill(&mut self, col: u16, row: u16, cols: u16, ch: char, style: TextStyle) {
        let ch = printable(ch);
        for col in col..col.saturating_add(cols) {
            self.set(col, row, Cell { ch, style });
        }
    }

    /// Copies all cells from `other`, which must have the same grid size.
    pub(crate) fn copy_from(&mut self, other: &Self) {
        debug_assert_eq!(self.size, other.size);
        self.cells.copy_from_slice(&other.cells);
    }

    /// Clears the cells in `rect`, splitting wide characters at its left and right edges.
    pub(crate) fn erase(&mut self, rect: CellRect) {
        let end = rect.col.saturating_add(rect.cols).min(self.size.cols);
        if rect.col >= end {
            return;
        }
        let rows = rect.row.saturating_add(rect.rows).min(self.size.rows);
        for row in rect.row..rows {
            self.split(rect.col, row);
            self.split(end - 1, row);
            for col in rect.col..end {
                self.set_raw(col, row, None);
            }
        }
    }

    /// Writes `text` starting at `(col, row)` within `cols` cells and returns the number of cells
    /// written. Control characters render as `?`, and a wide character that would cross the right
    /// boundary renders as a space.
    pub(crate) fn text(
        &mut self,
        col: u16,
        row: u16,
        cols: u16,
        text: &str,
        style: TextStyle,
    ) -> u16 {
        let mut used = 0;
        for ch in text.chars().map(printable) {
            let width = match width(ch) {
                // Skip zero-width combining marks.
                0 => continue,
                width => width,
            };
            let at = col.saturating_add(used);
            if used + width > cols || (width == 2 && self.index(at + 1, row).is_none()) {
                if width == 2 && used < cols {
                    self.set(at, row, Cell { ch: ' ', style });
                    used += 1;
                }
                break;
            }
            if width == 2 {
                self.split(at + 1, row);
                self.set(at, row, Cell { ch, style });
                self.set_raw(
                    at + 1,
                    row,
                    Some(Cell {
                        ch: WIDE_TAIL,
                        style,
                    }),
                );
            } else {
                self.set(at, row, Cell { ch, style });
            }
            used += width;
        }
        used
    }
}

/// Styled text grid drawn over and around graphics surfaces.
///
/// Obtain the layer from [`App::text`](crate::App::text). Cells start empty and transparent,
/// letting graphics surfaces behind text (fullscreen surfaces by default) show through. Setting
/// an explicit background color covers the surface beneath those cells.
///
/// Updates are diffed and flushed on the next [`App::next`](crate::App::next) call. When a
/// surface has a pending frame, text changes ship in the same synchronized update as that frame
/// so text and pixels stay in sync. Built-in UI chrome (status row, dialogs, and menus) draws on
/// top of this layer.
///
/// ```no_run
/// use tgk::{App, Options, Rgba8, TextStyle};
///
/// let mut app = App::open(Options::default())?;
/// let title = TextStyle::new().fg(Rgba8::opaque(0x53, 0xa0, 0xff)).bold();
/// app.text().print(2, 1, "Hello from tgk", title);
/// # Ok::<(), tgk::AppError>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextLayer {
    cells: Layer,
    /// Set when cells change; cleared when chrome recomposes.
    changed: bool,
}

impl TextLayer {
    pub(crate) fn new(size: GridSize) -> Self {
        Self {
            cells: Layer::new(size),
            changed: false,
        }
    }

    pub(crate) fn cells(&self) -> &Layer {
        &self.cells
    }

    /// Returns whether cells changed since the last call and clears the flag.
    pub(crate) fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    pub(crate) fn is_changed(&self) -> bool {
        self.changed
    }

    pub(crate) fn resize(&mut self, size: GridSize) {
        if size != self.cells.size() {
            self.cells.resize(size);
            self.changed = true;
        }
    }

    /// Returns the layer dimensions (matching the terminal grid).
    #[must_use]
    pub fn size(&self) -> GridSize {
        self.cells.size()
    }

    /// Clears every cell in the layer.
    pub fn clear(&mut self) {
        self.cells.clear();
        self.changed = true;
    }

    /// Writes `text` in `style` starting at `(col, row)`, clipping at the end of the row, and
    /// returns the number of columns written.
    ///
    /// Wide characters (such as CJK and emoji) occupy two columns; control characters render as
    /// `?`.
    pub fn print(&mut self, col: u16, row: u16, text: &str, style: TextStyle) -> u16 {
        let cols = self.size().cols.saturating_sub(col);
        self.print_within(col, row, cols, text, style)
    }

    /// Writes `text` like [`TextLayer::print`], clipping to at most `cols` columns.
    pub fn print_within(
        &mut self,
        col: u16,
        row: u16,
        cols: u16,
        text: &str,
        style: TextStyle,
    ) -> u16 {
        self.changed = true;
        self.cells.text(col, row, cols, text, style)
    }

    /// Fills `rect` with `ch` in `style`. Pass `' '` with a background color to paint an opaque
    /// block over the surface beneath. Control characters render as `?`.
    pub fn fill(&mut self, rect: CellRect, ch: char, style: TextStyle) {
        let end = rect.row.saturating_add(rect.rows);
        for row in rect.row..end {
            self.cells.fill(rect.col, row, rect.cols, ch, style);
        }
        self.changed = true;
    }

    /// Clears the cells in `rect` so whatever is beneath them shows through again.
    pub fn erase(&mut self, rect: CellRect) {
        self.cells.erase(rect);
        self.changed = true;
    }

    /// Returns the display width of `text` in terminal columns.
    #[must_use]
    pub fn width_of(text: &str) -> u16 {
        u16::try_from(text_width(text)).unwrap_or(u16::MAX)
    }

    /// Truncates `text` to at most `cols` columns, ending with `…` if shortened.
    #[must_use]
    pub fn truncate(text: &str, cols: u16) -> String {
        truncate(text, usize::from(cols))
    }
}

fn area(size: GridSize) -> usize {
    usize::from(size.cols) * usize::from(size.rows)
}

/// Returns the display width of `text` in terminal cells.
pub(crate) fn text_width(text: &str) -> usize {
    text.chars().map(|ch| usize::from(width(ch))).sum()
}

/// Truncates `text` to at most `cols` display cells, appending `…` if shortened.
pub(crate) fn truncate(text: &str, cols: usize) -> String {
    if text_width(text) <= cols {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let width = usize::from(width(ch));
        if used + width + 1 > cols {
            break;
        }
        out.push(ch);
        used += width;
    }
    if cols > 0 {
        out.push('…');
    }
    out
}

/// Replaces control characters with `?` so layers never store them.
fn printable(ch: char) -> char {
    if ch.is_control() { '?' } else { ch }
}

/// Returns the terminal cell width of `ch` (0 for combining marks, 2 for East Asian wide
/// characters and emoji, 1 otherwise).
pub(crate) fn width(ch: char) -> u16 {
    let code = u32::from(ch);
    let combining = matches!(code,
        0x0300..=0x036f | 0x0483..=0x0489 | 0x0591..=0x05bd | 0x0610..=0x061a
        | 0x064b..=0x065f | 0x0e31 | 0x0e34..=0x0e3a | 0x0e47..=0x0e4e
        | 0x1ab0..=0x1aff | 0x1dc0..=0x1dff | 0x200b..=0x200f | 0x20d0..=0x20ff
        | 0xfe00..=0xfe0f | 0xfe20..=0xfe2f);
    let wide = matches!(code,
        0x1100..=0x115f | 0x231a..=0x231b | 0x2329..=0x232a | 0x23e9..=0x23ec | 0x23f0
        | 0x23f3 | 0x25fd..=0x25fe | 0x2614..=0x2615 | 0x2648..=0x2653 | 0x267f | 0x2693
        | 0x26a1 | 0x26aa..=0x26ab | 0x26bd..=0x26be | 0x26c4..=0x26c5 | 0x26ce | 0x26d4
        | 0x26ea | 0x26f2..=0x26f3 | 0x26f5 | 0x26fa | 0x26fd | 0x2705 | 0x270a..=0x270b
        | 0x2728 | 0x274c | 0x274e | 0x2753..=0x2755 | 0x2757 | 0x2795..=0x2797 | 0x27b0
        | 0x27bf | 0x2b1b..=0x2b1c | 0x2b50 | 0x2b55 | 0x2e80..=0x303e | 0x3041..=0x33ff
        | 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xa000..=0xa4cf | 0xa960..=0xa97f
        | 0xac00..=0xd7a3 | 0xf900..=0xfaff | 0xfe10..=0xfe19 | 0xfe30..=0xfe6f
        | 0xff00..=0xff60 | 0xffe0..=0xffe6 | 0x1f004 | 0x1f0cf | 0x1f18e
        | 0x1f191..=0x1f19a | 0x1f200..=0x1f251 | 0x1f300..=0x1f64f | 0x1f680..=0x1f6ff
        | 0x1f7e0..=0x1f7eb | 0x1f90c..=0x1f9ff | 0x1fa70..=0x1faff | 0x20000..=0x3fffd);
    if combining {
        0
    } else if wide {
        2
    } else {
        1
    }
}

/// Kitty Unicode placeholder regions underlying the chrome layer.
///
/// When the chrome clears cells that overlap a placeholder surface, those cells must be restored
/// with placeholder characters rather than spaces.
pub(crate) type Beneath = [(CellRect, placeholder::Writer)];

/// Diffs `shown` against `next`, writing minimal escape sequences to `out` and updating `shown`.
///
/// Cells that become `None` in `next` are erased by writing spaces—or restored with Unicode
/// placeholders when they overlap `beneath`. Placeholder runs immediately following chrome cells
/// are also rewritten so implicit column numbering stays intact. Returns `true` if any bytes
/// were written.
pub(crate) fn update(
    shown: &mut Layer,
    next: &Layer,
    beneath: &Beneath,
    out: &mut Vec<u8>,
) -> bool {
    debug_assert_eq!(shown.size, next.size);
    let start = out.len();
    let mut pen: Option<TextStyle> = None;
    let cols = next.size.cols;
    for row in 0..next.size.rows {
        let mut col = 0;
        while col < cols {
            let Some(first) = target(shown, next, col, row) else {
                col += 1;
                continue;
            };
            if first == BLANK
                && let Some(end) = restore(shown, next, beneath, col, row, out)
            {
                pen = None;
                col = end;
                continue;
            }
            // Emit a contiguous run of changed cells. If the run starts on a wide-character
            // tail, back up one column so the full character is rewritten together.
            let mut at = if first.ch == WIDE_TAIL {
                col.saturating_sub(1)
            } else {
                col
            };
            let mut forced = at < col;
            sequence::cursor_to(out, at, row);
            while at < cols {
                let cell = if forced {
                    next.cell(at, row)
                } else {
                    target(shown, next, at, row)
                };
                forced = false;
                let Some(cell) = cell else {
                    break;
                };
                // Stop before an erase over placeholders so `restore` can rewrite them.
                if cell == BLANK && placeholders_at(beneath, at, row).is_some() {
                    break;
                }
                if pen != Some(cell.style) {
                    write_style(cell.style, out);
                    pen = Some(cell.style);
                }
                let ch = if cell.ch == WIDE_TAIL { ' ' } else { cell.ch };
                let mut bytes = [0; 4];
                out.extend_from_slice(ch.encode_utf8(&mut bytes).as_bytes());
                shown.set_raw(at, row, Some(cell));
                at += 1;
                if width(ch) == 2 && at < cols {
                    shown.set_raw(at, row, next.cell(at, row));
                    at += 1;
                }
            }
            col = at;
            if at < cols
                && shows_beneath(shown, next, at, row)
                && let Some(end) = restore(shown, next, beneath, at, row, out)
            {
                pen = None;
                col = end;
            }
        }
    }
    if out.len() > start {
        sequence::reset_rendition(out);
        true
    } else {
        false
    }
}

/// Finds the underlying placeholder surface covering `(col, row)`, if any.
fn placeholders_at(
    beneath: &Beneath,
    col: u16,
    row: u16,
) -> Option<&(CellRect, placeholder::Writer)> {
    beneath
        .iter()
        .find(|(rect, _)| rect.contains(CellPos::new(col, row)))
}

/// Restores Kitty Unicode placeholder cells from `(col, row)` until the next chrome cell or the
/// end of the surface, returning the column after the restored run.
///
/// Placeholder cells without explicit column diacritics inherit their column from the cell to
/// their left, so we rewrite any placeholder run immediately following chrome cells as well.
/// Because diacritics only address the first 297 columns, a run starting beyond column 296 backs
/// up to column 296 if unobstructed; if chrome blocks the path back, the trailing cells are
/// erased with spaces until the chrome moves away.
fn restore(
    shown: &mut Layer,
    next: &Layer,
    beneath: &Beneath,
    col: u16,
    row: u16,
    out: &mut Vec<u8>,
) -> Option<u16> {
    let (rect, writer) = placeholders_at(beneath, col, row)?;
    let last = u16::try_from(rect.end_col())
        .unwrap_or(u16::MAX)
        .min(next.size.cols);
    let mut end = col;
    while end < last && target(shown, next, end, row) == Some(BLANK) {
        shown.set_raw(end, row, Some(BLANK));
        end += 1;
    }
    while end < last && shows_beneath(shown, next, end, row) {
        end += 1;
    }
    let left = rect.pos().col;
    let mut start = col;
    while start - left > placeholder::MAX_DIACRITIC_VALUE
        && shows_beneath(shown, next, start - 1, row)
    {
        start -= 1;
    }
    if start - left > placeholder::MAX_DIACRITIC_VALUE {
        sequence::cursor_to(out, col, row);
        sequence::reset_rendition(out);
        out.extend(std::iter::repeat_n(b' ', usize::from(end - col)));
        return Some(end);
    }
    sequence::cursor_to(out, start, row);
    // Reset SGR attributes before emitting placeholders, which encode image IDs in fg color.
    sequence::reset_rendition(out);
    writer.write_cells(row - rect.pos().row, start - left..end - left, out);
    Some(end)
}

/// Returns `true` if `(col, row)` is transparent in both `shown` and `next`.
fn shows_beneath(shown: &Layer, next: &Layer, col: u16, row: u16) -> bool {
    next.cell(col, row).is_none() && shown.cell(col, row).is_none_or(|cell| cell == BLANK)
}

/// Returns the cell that must be written at `(col, row)` to transition `shown` to `next`, or
/// `None` if the terminal already displays the right cell.
fn target(shown: &Layer, next: &Layer, col: u16, row: u16) -> Option<Cell> {
    let index = next.index(col, row)?;
    let want = match (next.cells[index], shown.cells[index]) {
        (Some(cell), _) => cell,
        (None, Some(cell)) if cell != BLANK => BLANK,
        (None, _) => return None,
    };
    (shown.cells[index] != Some(want)).then_some(want)
}

/// Emits SGR escape sequences for `style`.
fn write_style(style: TextStyle, out: &mut Vec<u8>) {
    let rgb = |Rgba8 { r, g, b, .. }: Rgba8| [r, g, b];
    sequence::set_rendition(out, style.attributes, style.fg.map(rgb), style.bg.map(rgb));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(shown: &mut Layer, next: &Layer) -> String {
        written_over(shown, next, &[])
    }

    fn written_over(shown: &mut Layer, next: &Layer, beneath: &Beneath) -> String {
        let mut out = Vec::new();
        update(shown, next, beneath, &mut out);
        String::from_utf8(out).unwrap().replace('\x1b', "⎋")
    }

    #[test]
    fn only_cells_that_change_are_written() {
        let size = GridSize::new(10, 3);
        let mut shown = Layer::new(size);
        let mut next = Layer::new(size);
        let style = TextStyle::default();
        assert_eq!(next.text(2, 1, 8, "hello", style), 5);
        assert_eq!(written(&mut shown, &next), "⎋[2;3H⎋[0mhello⎋[0m");
        assert_eq!(shown, next);
        assert_eq!(written(&mut shown, &next), "", "nothing changed");
        next.text(2, 1, 8, "help!", style);
        assert_eq!(written(&mut shown, &next), "⎋[2;6H⎋[0mp!⎋[0m");
        // Previously drawn cells are erased; untouched cells are skipped.
        next.clear();
        assert_eq!(written(&mut shown, &next), "⎋[2;3H⎋[0m     ⎋[0m");
        assert_eq!(written(&mut shown, &next), "");
    }

    #[test]
    fn forgotten_cells_are_all_written_again() {
        let size = GridSize::new(6, 2);
        let mut shown = Layer::new(size);
        let mut next = Layer::new(size);
        next.text(1, 0, 5, "ab", TextStyle::default());
        written(&mut shown, &next);
        // The terminal may have moved earlier output, so blank cells are rewritten too.
        shown.forget();
        assert_eq!(
            written(&mut shown, &next),
            "⎋[1;1H⎋[0m ab   ⎋[2;1H      ⎋[0m"
        );
        assert_eq!(written(&mut shown, &next), "");
    }

    #[test]
    fn forgotten_cells_over_placeholder_text_write_it_back() {
        let size = GridSize::new(6, 1);
        let beneath = surface(0, 0, 6, 1);
        let mut shown = Layer::new(size);
        let mut next = Layer::new(size);
        let style = TextStyle::colors(Rgba8::WHITE, Rgba8::BLACK);
        next.text(2, 0, 2, "ok", style);
        shown.forget();
        assert_eq!(
            written_over(&mut shown, &next, &beneath),
            format!(
                "⎋[1;1H⎋[0m{}⎋[1;3H⎋[0;38;2;255;255;255;48;2;0;0;0mok⎋[1;5H⎋[0m{}⎋[0m",
                text(&beneath, 0, 0..2),
                text(&beneath, 0, 4..6)
            )
        );
        assert_eq!(written_over(&mut shown, &next, &beneath), "");
    }

    fn surface(col: u16, row: u16, cols: u16, rows: u16) -> [(CellRect, placeholder::Writer); 1] {
        let image = tgk_protocol::kitty::ImageId::new(42).unwrap();
        let writer = placeholder::Writer::new(image, cols, rows).unwrap();
        [(
            CellRect::new(CellPos::new(col, row), GridSize::new(cols, rows)),
            writer,
        )]
    }

    fn text(surface: &Beneath, row: u16, cols: std::ops::Range<u16>) -> String {
        let mut out = Vec::new();
        surface[0].1.write_cells(row, cols, &mut out);
        String::from_utf8(out).unwrap().replace('\x1b', "⎋")
    }

    #[test]
    fn erasing_over_placeholder_text_writes_it_back() {
        let size = GridSize::new(10, 3);
        let mut shown = Layer::new(size);
        let mut next = Layer::new(size);
        let style = TextStyle::colors(Rgba8::WHITE, Rgba8::BLACK);
        next.text(1, 1, 8, "dialog!!", style);
        written(&mut shown, &next);
        // Surface with placeholders covering cols 3..7 on rows 1..3.
        let beneath = surface(3, 1, 4, 2);
        next.clear();
        assert_eq!(
            written_over(&mut shown, &next, &beneath),
            format!(
                "⎋[2;2H⎋[0m  ⎋[2;4H⎋[0m{}⎋[2;8H⎋[0m  ⎋[0m",
                text(&beneath, 0, 0..4)
            )
        );
        assert_eq!(written_over(&mut shown, &next, &beneath), "");
    }

    #[test]
    fn placeholder_text_after_the_columns_diacritics_number_is_written_from_one_they_do() {
        // 310-column placeholder surface with chrome overlays past column 296 on both rows.
        let size = GridSize::new(310, 2);
        let mut shown = Layer::new(size);
        let mut next = Layer::new(size);
        let style = TextStyle::colors(Rgba8::WHITE, Rgba8::BLACK);
        next.text(300, 0, 5, "hello", style);
        next.text(290, 1, 8, "menuitem", style);
        next.text(298, 1, 5, "close", style);
        written(&mut shown, &next);
        let beneath = surface(0, 0, 310, 2);
        // Remove everything except the menu on row 1. Row 0 backs up to column 296 (the last
        // diacritic-addressable column) to rewrite 296..310; row 1 is blocked by the menu, so
        // 298..310 is erased with spaces instead.
        let mut next = Layer::new(size);
        next.text(290, 1, 8, "menuitem", style);
        assert_eq!(
            written_over(&mut shown, &next, &beneath),
            format!(
                "⎋[1;297H⎋[0m{}⎋[2;299H⎋[0m            ⎋[0m",
                text(&beneath, 0, 296..310)
            )
        );
        assert_eq!(written_over(&mut shown, &next, &beneath), "");
    }

    #[test]
    fn placeholder_text_after_the_chromes_cells_starts_again_after_them() {
        let size = GridSize::new(10, 2);
        let beneath = surface(1, 0, 8, 2);
        let mut shown = Layer::new(size);
        let mut next = Layer::new(size);
        let style = TextStyle::colors(Rgba8::WHITE, Rgba8::BLACK);
        next.text(3, 1, 3, "abc", style);
        next.text(7, 0, 3, "xyz", style);
        // Placeholders after the row-1 overlay restart at column 6; row 0 extends past the surface.
        assert_eq!(
            written_over(&mut shown, &next, &beneath),
            format!(
                "⎋[1;8H⎋[0;38;2;255;255;255;48;2;0;0;0mxyz⎋[2;4Habc⎋[2;7H⎋[0m{}⎋[0m",
                text(&beneath, 1, 5..8)
            )
        );
        assert_eq!(written_over(&mut shown, &next, &beneath), "");

        // Growing the row-1 overlay by one column shifts where the trailing placeholders restart.
        next.text(3, 1, 4, "abcd", style);
        assert_eq!(
            written_over(&mut shown, &next, &beneath),
            format!(
                "⎋[2;7H⎋[0;38;2;255;255;255;48;2;0;0;0md⎋[2;8H⎋[0m{}⎋[0m",
                text(&beneath, 1, 6..8)
            )
        );
    }

    #[test]
    fn placeholder_text_after_the_chromes_cells_beyond_the_columns_diacritics_number_is_erased() {
        // Overlay at cols 300..305 blocks restarting placeholders beyond col 296, so cols 305..310
        // are erased until the overlay clears.
        let size = GridSize::new(312, 1);
        let beneath = surface(0, 0, 310, 1);
        let mut shown = Layer::new(size);
        let mut next = Layer::new(size);
        let style = TextStyle::colors(Rgba8::WHITE, Rgba8::BLACK);
        next.text(300, 0, 5, "hello", style);
        assert_eq!(
            written_over(&mut shown, &next, &beneath),
            "⎋[1;301H⎋[0;38;2;255;255;255;48;2;0;0;0mhello⎋[1;306H⎋[0m     ⎋[0m"
        );
        assert_eq!(written_over(&mut shown, &next, &beneath), "");
        next.clear();
        assert_eq!(
            written_over(&mut shown, &next, &beneath),
            format!("⎋[1;297H⎋[0m{}⎋[0m", text(&beneath, 0, 296..310))
        );
    }

    #[test]
    fn styles_change_the_pen_only_where_they_change() {
        let size = GridSize::new(6, 1);
        let mut shown = Layer::new(size);
        let mut next = Layer::new(size);
        let red = TextStyle::colors(Rgba8::opaque(255, 0, 0), Rgba8::opaque(1, 2, 3)).bold();
        next.text(0, 0, 3, "ab", red);
        next.text(2, 0, 3, "cd", TextStyle::default());
        assert_eq!(
            written(&mut shown, &next),
            "⎋[1;1H⎋[0;1;38;2;255;0;0;48;2;1;2;3mab⎋[0mcd⎋[0m"
        );
    }

    #[test]
    fn wide_characters_take_two_cells_and_are_written_whole() {
        let size = GridSize::new(5, 1);
        let mut shown = Layer::new(size);
        let mut next = Layer::new(size);
        // Second wide char would straddle the 4-cell limit, so it becomes a space.
        assert_eq!(next.text(0, 0, 4, "a日本", TextStyle::default()), 4);
        assert_eq!(next.cell(1, 0).map(|cell| cell.ch), Some('日'));
        assert_eq!(next.cell(2, 0).map(|cell| cell.ch), Some(WIDE_TAIL));
        assert_eq!(written(&mut shown, &next), "⎋[1;1H⎋[0ma日 ⎋[0m");
        // Changing only the tail cell still rewrites the full wide character.
        let mut changed = next.clone();
        let other = TextStyle::colors(Rgba8::BLACK, Rgba8::WHITE);
        changed.set_raw(
            2,
            0,
            Some(Cell {
                ch: WIDE_TAIL,
                style: other,
            }),
        );
        assert_eq!(written(&mut shown, &changed), "⎋[1;2H⎋[0m日⎋[0m");
        assert_eq!(shown, changed);
        // Overwriting one half of a wide character replaces the other half with a space.
        let mut split = next.clone();
        split.text(2, 0, 1, "x", TextStyle::default());
        assert_eq!(split.cell(1, 0).map(|cell| cell.ch), Some(' '));
        assert_eq!(written(&mut shown, &split), "⎋[1;2H⎋[0m x⎋[0m");
        let mut layer = Layer::new(size);
        assert_eq!(layer.text(0, 0, 3, "ab日", TextStyle::default()), 3);
        assert_eq!(layer.cell(2, 0).map(|cell| cell.ch), Some(' '));
        // Wide characters also cannot straddle the right edge of the grid.
        let mut layer = Layer::new(size);
        assert_eq!(layer.text(0, 0, 5, "a日本", TextStyle::default()), 5);
        assert_eq!(layer.text(4, 0, 2, "日", TextStyle::default()), 1);
        assert_eq!(layer.cell(4, 0).map(|cell| cell.ch), Some(' '));
        assert_eq!(
            layer.cell(3, 0).map(|cell| cell.ch),
            Some(' '),
            "本 was split"
        );
    }

    #[test]
    fn erasing_a_wide_character_erases_both_its_cells() {
        let size = GridSize::new(4, 1);
        let mut shown = Layer::new(size);
        let mut next = Layer::new(size);
        next.text(1, 0, 3, "日", TextStyle::default());
        written(&mut shown, &next);
        next.clear();
        assert_eq!(written(&mut shown, &next), "⎋[1;2H⎋[0m  ⎋[0m");
    }

    #[test]
    fn text_is_measured_and_cut_to_fit() {
        assert_eq!(text_width("abc"), 3);
        assert_eq!(text_width("日本"), 4);
        assert_eq!(text_width("e\u{301}"), 1);
        assert_eq!(truncate("hello world", 8), "hello w…");
        assert_eq!(truncate("hello", 8), "hello");
        assert_eq!(truncate("日本語の文", 5), "日本…");
        assert_eq!(width('😀'), 2);
        assert_eq!(width('—'), 1);
        let mut layer = Layer::new(GridSize::new(4, 1));
        assert_eq!(layer.text(0, 0, 4, "a\tb\u{301}", TextStyle::default()), 3);
        assert_eq!(layer.cell(1, 0).map(|cell| cell.ch), Some('?'));
    }

    #[test]
    fn the_text_layer_prints_fills_and_erases_within_its_grid() {
        let mut text = TextLayer::new(GridSize::new(8, 2));
        assert!(!text.is_changed());
        let style = TextStyle::new().fg(Rgba8::WHITE).bold().italic();
        assert_eq!(
            text.print(5, 0, "hello", style),
            3,
            "cut at the end of the row"
        );
        assert!(text.take_changed() && !text.take_changed());
        assert_eq!(text.cells().row_text(0), "     hel");
        // The second wide character doesn't fit in three columns, so it renders as a space.
        assert_eq!(text.print_within(0, 1, 3, "日本語", style), 3);
        assert_eq!(text.cells().row_text(1), "日\0");
        text.fill(
            CellRect::new(CellPos::new(4, 1), GridSize::new(9, 1)),
            '·',
            style,
        );
        assert_eq!(text.cells().row_text(1), "日\0  ····");
        // Erasing one half of a wide character clears it and replaces the other half with a space.
        text.erase(CellRect::new(CellPos::new(1, 1), GridSize::new(4, 1)));
        assert_eq!(text.cells().row_text(1), "     ···");
        assert_eq!(text.cells().cell(1, 1), None);
        assert_eq!(text.cells().cell(0, 1).map(|cell| cell.ch), Some(' '));
        assert_eq!(TextLayer::width_of("日本 ok"), 7);
        assert_eq!(TextLayer::truncate("日本 ok", 4), "日…");
        // Control characters fill as `?`, matching printed text.
        text.fill(
            CellRect::new(CellPos::new(0, 0), GridSize::new(2, 1)),
            '\u{1b}',
            style,
        );
        assert_eq!(text.cells().row_text(0), "??   hel");
        text.clear();
        assert!(text.take_changed());
        assert_eq!(text.cells().row_text(0), "");
        text.resize(GridSize::new(8, 2));
        assert!(!text.is_changed(), "the same size");
        text.resize(GridSize::new(4, 4));
        assert_eq!(text.size(), GridSize::new(4, 4));
        assert!(text.is_changed());
    }

    #[test]
    fn styles_combine_their_attributes() {
        let style = TextStyle::new()
            .dim()
            .underline()
            .strikethrough()
            .reverse()
            .bg(Rgba8::BLACK);
        let mut out = Vec::new();
        write_style(style, &mut out);
        assert_eq!(out, b"\x1b[0;2;4;7;9;48;2;0;0;0m");
        assert_eq!(TextStyle::new(), TextStyle::default());
    }

    #[test]
    fn resizing_keeps_the_cells_still_inside() {
        let mut layer = Layer::new(GridSize::new(4, 2));
        layer.text(0, 1, 4, "abcd", TextStyle::default());
        layer.resize(GridSize::new(2, 3));
        assert_eq!(layer.size(), GridSize::new(2, 3));
        assert_eq!(layer.cell(1, 1).map(|cell| cell.ch), Some('b'));
        assert_eq!(layer.cell(0, 2), None);
    }
}
