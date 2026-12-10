//! Minimal screen text grid tracking Unicode placeholder cells, colors, diacritics, and scrolling.

use crate::parser::{Param, Params};
use crate::placeholder::{PLACEHOLDER, diacritic_value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Cell {
    pub(super) ch: char,
    /// First three combining marks stored as `diacritic_value + 1`, or `0` for other marks.
    pub(super) marks: [u16; 3],
    pub(super) mark_count: u8,
    /// Foreground color encoded as a kitty image id (0 = default, palette index, or 24-bit RGB).
    pub(super) fg: u32,
    /// Underline color encoded as a kitty placement id.
    pub(super) underline: u32,
}

impl Cell {
    pub(super) const BLANK: Self = Self {
        ch: ' ',
        marks: [0; 3],
        mark_count: 0,
        fg: 0,
        underline: 0,
    };
}

/// Active SGR colors for newly printed text cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Pen {
    pub(super) fg: u32,
    pub(super) underline: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Grid {
    cols: u16,
    rows: u16,
    cells: Vec<Cell>,
}

impl Grid {
    pub(super) fn new(cols: u16, rows: u16) -> Self {
        Self {
            cols,
            rows,
            cells: vec![Cell::BLANK; usize::from(cols) * usize::from(rows)],
        }
    }

    fn index(&self, col: u16, row: u16) -> usize {
        usize::from(row) * usize::from(self.cols) + usize::from(col)
    }

    pub(super) fn cell(&self, col: u16, row: u16) -> &Cell {
        &self.cells[self.index(col, row)]
    }

    pub(super) fn cell_mut(&mut self, col: u16, row: u16) -> &mut Cell {
        let index = self.index(col, row);
        &mut self.cells[index]
    }

    /// Blanks columns `from..to` of `row`.
    pub(super) fn erase(&mut self, row: u16, from: u16, to: u16) {
        let start = self.index(from.min(self.cols), row);
        let end = self.index(to.min(self.cols), row);
        self.cells[start..end].fill(Cell::BLANK);
    }

    /// Blanks whole rows `from..to`.
    pub(super) fn erase_rows(&mut self, from: u16, to: u16) {
        let start = self.index(0, from.min(self.rows));
        let end = self.index(0, to.min(self.rows));
        self.cells[start..end].fill(Cell::BLANK);
    }

    /// Moves every row up by `lines`, blanking the rows that come in at the bottom.
    pub(super) fn scroll_up(&mut self, lines: u16) {
        let lines = lines.min(self.rows);
        let shift = usize::from(lines) * usize::from(self.cols);
        self.cells.rotate_left(shift);
        let len = self.cells.len();
        self.cells[len - shift..].fill(Cell::BLANK);
    }

    /// Visits every Unicode placeholder cell on the grid, resolving omitted row, column, and
    /// high-byte diacritics using kitty's continuation inference rules.
    pub(super) fn placeholders(&self, mut each: impl FnMut(PlaceholderCell)) {
        for row in 0..self.rows {
            // Stored 1-based so `0` means omitted.
            let mut previous: Option<(u32, u32, u16, u16, u16)> = None;
            for col in 0..self.cols {
                let cell = self.cell(col, row);
                if cell.ch != PLACEHOLDER {
                    previous = None;
                    continue;
                }
                let [given_row, given_col, given_high] = cell.marks;
                let continued = previous.filter(|&(fg, underline, prev_row, prev_col, high)| {
                    fg == cell.fg
                        && underline == cell.underline
                        && (given_row == 0 || given_row == prev_row)
                        && (given_col == 0 || given_col == prev_col + 1)
                        && (given_high == 0 || given_high == high)
                });
                let (image_row, image_col, high) = match continued {
                    Some((_, _, prev_row, prev_col, high)) => (prev_row, prev_col + 1, high),
                    None => (given_row.max(1), given_col.max(1), given_high.max(1)),
                };
                previous = Some((cell.fg, cell.underline, image_row, image_col, high));
                // The high byte is a byte: kitty keeps its low eight bits.
                let high = u32::from(high - 1) & 0xff;
                each(PlaceholderCell {
                    col,
                    row,
                    image: cell.fg & 0x00ff_ffff | high << 24,
                    placement: cell.underline,
                    image_row: u32::from(image_row - 1),
                    image_col: u32::from(image_col - 1),
                });
            }
        }
    }
}

/// Resolved Unicode placeholder cell pointing to a cell in a virtual placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PlaceholderCell {
    pub(super) col: u16,
    pub(super) row: u16,
    pub(super) image: u32,
    pub(super) placement: u32,
    pub(super) image_row: u32,
    pub(super) image_col: u32,
}

/// Returns `true` if `ch` is a placeholder diacritic or combining mark attached to the prior cell.
pub(super) fn is_combining(ch: char) -> bool {
    diacritic_value(ch).is_some()
        || matches!(
            u32::from(ch),
            0x0300..=0x036f | 0x1ab0..=0x1aff | 0x1dc0..=0x1dff | 0x20d0..=0x20ff | 0xfe20..=0xfe2f
        )
}

pub(super) fn add_mark(cell: &mut Cell, mark: char) {
    if let Some(slot) = cell.marks.get_mut(usize::from(cell.mark_count)) {
        *slot = diacritic_value(mark).map_or(0, |value| value + 1);
        cell.mark_count += 1;
    }
}

/// Updates `pen` with foreground/underline colors and resets from SGR parameters.
pub(super) fn select_graphic_rendition(pen: &mut Pen, params: Params<'_>) {
    let list: Vec<Param<'_>> = params.iter().collect();
    if list.is_empty() {
        *pen = Pen::default();
        return;
    }
    let mut index = 0;
    while let Some(param) = list.get(index) {
        let code = param.value().unwrap_or(0);
        let mut consumed = 1;
        match code {
            0 => *pen = Pen::default(),
            30..=37 => pen.fg = code - 30,
            90..=97 => pen.fg = code - 90 + 8,
            39 => pen.fg = 0,
            59 => pen.underline = 0,
            38 | 58 => {
                let color;
                (color, consumed) = extended_color(&list[index..]);
                if let Some(color) = color {
                    if code == 38 {
                        pen.fg = color;
                    } else {
                        pen.underline = color;
                    }
                }
            }
            _ => {}
        }
        index += consumed;
    }
}

/// Parses an extended SGR color (`38`/`58`) in semicolon or colon form and returns `(color, params_consumed)`.
fn extended_color(list: &[Param<'_>]) -> (Option<u32>, usize) {
    let Some(first) = list.first() else {
        return (None, 1);
    };
    let rgb = |red: Option<u32>, green: Option<u32>, blue: Option<u32>| {
        let channel = |value: Option<u32>| value.filter(|&value| value <= 255);
        Some(channel(red)? << 16 | channel(green)? << 8 | channel(blue)?)
    };
    if first.subparams().count() > 1 {
        let count = first.subparams().count();
        let color = match first.subparam(1) {
            Some(5) => first.subparam(2).filter(|&index| index <= 255),
            Some(2) if count >= 6 => rgb(first.subparam(3), first.subparam(4), first.subparam(5)),
            Some(2) => rgb(first.subparam(2), first.subparam(3), first.subparam(4)),
            _ => None,
        };
        return (color, 1);
    }
    let value = |index: usize| list.get(index).and_then(Param::value);
    match value(1) {
        Some(5) => (value(2).filter(|&index| index <= 255), 3),
        Some(2) => (rgb(value(2), value(3), value(4)), 5),
        _ => (None, 2),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::placeholder::diacritic;

    fn pen(params: &str) -> Pen {
        let mut pen = Pen {
            fg: 99,
            underline: 99,
        };
        select_graphic_rendition(&mut pen, Params::new(params.as_bytes()));
        pen
    }

    #[test]
    fn colors_become_ids() {
        assert_eq!(pen("38;2;1;2;3").fg, 0x01_0203);
        assert_eq!(pen("38:2::1:2:3").fg, 0x01_0203);
        assert_eq!(pen("38:2:1:2:3").fg, 0x01_0203);
        assert_eq!(pen("38;5;200").fg, 200);
        assert_eq!(pen("38:5:200").fg, 200);
        assert_eq!(pen("31").fg, 1);
        assert_eq!(pen("97").fg, 15);
        assert_eq!(pen("39").fg, 0);
        assert_eq!(pen("58;2;0;0;7").underline, 7);
        assert_eq!(pen("58:5:9").underline, 9);
        assert_eq!(pen("59").underline, 0);
        assert_eq!(pen(""), Pen::default());
        assert_eq!(pen("0"), Pen::default());
        assert_eq!(
            pen("1;38;2;0;1;0;4"),
            Pen {
                fg: 0x100,
                underline: 99
            }
        );
    }

    #[test]
    fn bad_colors_are_skipped_whole() {
        assert_eq!(pen("38;2;256;0;0;31").fg, 1);
        assert_eq!(pen("38;5;256").fg, 99);
        assert_eq!(pen("38;9;1;31").fg, 1);
        assert_eq!(pen("38").fg, 99);
    }

    #[test]
    fn combining_marks() {
        assert!(is_combining('\u{0305}'));
        assert!(is_combining('\u{0301}'));
        assert!(is_combining(diacritic(296).unwrap()));
        assert!(!is_combining('a'));
        assert!(!is_combining(PLACEHOLDER));
        let mut cell = Cell::BLANK;
        for mark in ['\u{0305}', '\u{0301}', '\u{030E}', '\u{030D}'] {
            add_mark(&mut cell, mark);
        }
        // U+0301 is a combining mark but not a placeholder diacritic; a fourth is dropped.
        assert_eq!((cell.marks, cell.mark_count), ([1, 0, 3], 3));
    }

    fn grid_with(text: &[(u16, u16, &str, u32, u32)]) -> Grid {
        let mut grid = Grid::new(8, 3);
        for &(col, row, cell_text, fg, underline) in text {
            let mut chars = cell_text.chars();
            let cell = grid.cell_mut(col, row);
            cell.ch = chars.next().unwrap();
            cell.fg = fg;
            cell.underline = underline;
            for mark in chars {
                add_mark(cell, mark);
            }
        }
        grid
    }

    fn placeholders(grid: &Grid) -> Vec<(u16, u16, u32, u32, u32, u32)> {
        let mut found = Vec::new();
        grid.placeholders(|cell| {
            found.push((
                cell.col,
                cell.row,
                cell.image,
                cell.placement,
                cell.image_row,
                cell.image_col,
            ));
        });
        found
    }

    #[test]
    fn placeholder_runs_infer_what_they_leave_out() {
        let p = PLACEHOLDER;
        let d = |value| diacritic(value).unwrap();
        let grid = grid_with(&[
            // Row 2 of the image, columns inferred; the high byte 5 on the first cell.
            (1, 0, &format!("{p}{}{}{}", d(2), d(0), d(5)), 42, 0),
            (2, 0, &p.to_string(), 42, 0),
            (3, 0, &p.to_string(), 42, 0),
            // Another placement id breaks the run: it starts again at row 0, column 0.
            (4, 0, &p.to_string(), 42, 3),
            // A gap breaks it too.
            (6, 0, &format!("{p}{}{}", d(1), d(4)), 42, 3),
            // A column that does not follow starts a new run where it says.
            (0, 1, &format!("{p}{}", d(0)), 7, 0),
            (1, 1, &format!("{p}{}{}", d(0), d(5)), 7, 0),
            (2, 1, &p.to_string(), 7, 0),
        ]);
        let id = 0x0500_002a;
        assert_eq!(
            placeholders(&grid),
            [
                (1, 0, id, 0, 2, 0),
                (2, 0, id, 0, 2, 1),
                (3, 0, id, 0, 2, 2),
                (4, 0, 42, 3, 0, 0),
                (6, 0, 42, 3, 1, 4),
                (0, 1, 7, 0, 0, 0),
                (1, 1, 7, 0, 0, 5),
                (2, 1, 7, 0, 0, 6),
            ]
        );
    }

    #[test]
    fn the_high_byte_keeps_eight_bits() {
        let p = PLACEHOLDER;
        let d = |value| diacritic(value).unwrap();
        let grid = grid_with(&[(0, 0, &format!("{p}{}{}{}", d(0), d(0), d(256 + 3)), 1, 0)]);
        assert_eq!(placeholders(&grid), [(0, 0, 0x0300_0001, 0, 0, 0)]);
    }

    #[test]
    fn scrolling_and_erasing() {
        let mut grid = grid_with(&[(0, 0, "a", 0, 0), (0, 1, "b", 0, 0), (5, 2, "c", 0, 0)]);
        grid.scroll_up(1);
        assert_eq!(grid.cell(0, 0).ch, 'b');
        assert_eq!(grid.cell(5, 1).ch, 'c');
        assert_eq!(grid.cell(0, 2).ch, ' ');
        grid.erase(1, 0, 6);
        assert_eq!(grid.cell(5, 1).ch, ' ');
        grid.cell_mut(7, 0).ch = 'x';
        grid.erase_rows(0, 3);
        assert_eq!(grid, Grid::new(8, 3));
        grid.scroll_up(9);
        assert_eq!(grid, Grid::new(8, 3));
    }
}
