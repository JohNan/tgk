//! Non-graphics terminal behavior: text, cursor motion, erasing, screens, synchronized updates, and fences.

use super::media::Media;
use super::rules::Rule;
use super::store::{Anchor, Store};
use super::text::{Cell, add_mark, is_combining, select_graphic_rendition};
use super::{Model, Screen};
use crate::encode::push_decimal;
use crate::parser::{Csi, Parser, Token};
use crate::sequence::DecMode;

const DEVICE_ATTRIBUTES: &[u8] = b"\x1b[?62c";
const OPERATING_STATUS: &[u8] = b"\x1b[0n";

impl<M: Media> Model<M> {
    pub(super) fn token(&mut self, token: Token<'_>) {
        match token {
            Token::Char(ch) => self.print(ch),
            Token::Control(byte) => self.control(byte),
            Token::Esc(esc) if esc.intermediates.is_empty() => self.escape(esc.final_byte),
            Token::Csi(csi) => self.csi(&csi),
            Token::Apc(body) if self.behind_tmux && !self.passing_through => {
                self.discarded_by_tmux(body);
            }
            Token::Apc(body) => self.apc(body),
            Token::Dcs(dcs) => {
                if let Some(body) = dcs.tmux_passthrough() {
                    self.passthrough(body);
                }
            }
            _ => {}
        }
    }

    /// Parses and executes the payload of a tmux passthrough DCS wrapper as the outer terminal.
    fn passthrough(&mut self, body: &[u8]) {
        let mut parser = Parser::with_limits(super::LIMITS);
        self.passing_through = true;
        parser.advance(body, |token| self.token(token));
        self.passing_through = false;
        let stats = parser.stats();
        if stats.malformed + stats.oversized > 0 {
            let sequences = stats.malformed + stats.oversized;
            self.violate_in("tmux passthrough wrapper", Rule::Unparsable { sequences });
        }
        if !parser.is_idle() {
            self.violate_in("tmux passthrough wrapper", Rule::SplitPassthrough);
        }
    }

    fn print(&mut self, ch: char) {
        if is_combining(ch) {
            let cursor = self.cursor;
            let col = if cursor.pending_wrap {
                cursor.col
            } else if let Some(col) = cursor.col.checked_sub(1) {
                col
            } else {
                return;
            };
            add_mark(self.screen_mut().grid.cell_mut(col, cursor.row), ch);
            return;
        }
        if self.cursor.pending_wrap {
            self.cursor.col = 0;
            self.linefeed();
        }
        let cursor = self.cursor;
        *self.screen_mut().grid.cell_mut(cursor.col, cursor.row) = Cell {
            ch,
            fg: cursor.pen.fg,
            underline: cursor.pen.underline,
            ..Cell::BLANK
        };
        if cursor.col + 1 < self.geometry.cols {
            self.cursor.col += 1;
        } else if self.autowrap {
            // The cursor stays on the last column until the next character wraps.
            self.cursor.pending_wrap = true;
        }
    }

    fn control(&mut self, byte: u8) {
        match byte {
            // Backspace.
            0x08 => self.move_to(self.cursor.col.saturating_sub(1), self.cursor.row),
            // Tab: to the next multiple of eight columns.
            0x09 => {
                let next = (self.cursor.col / 8 + 1).saturating_mul(8);
                self.move_to(next, self.cursor.row);
            }
            // Line feed, vertical tab and form feed.
            0x0a..=0x0c => self.linefeed(),
            // Carriage return.
            0x0d => self.move_to(0, self.cursor.row),
            _ => {}
        }
    }

    fn escape(&mut self, final_byte: u8) {
        match final_byte {
            // Save and restore the cursor (DECSC, DECRC).
            b'7' => self.saved = Some(self.cursor),
            b'8' => self.cursor = self.saved.unwrap_or_default(),
            // Index, and next line.
            b'D' => self.linefeed(),
            b'E' => {
                self.move_to(0, self.cursor.row);
                self.linefeed();
            }
            _ => {}
        }
    }

    fn csi(&mut self, csi: &Csi<'_>) {
        let params = csi.params;
        // A count or position: one when absent or zero.
        let count = |index| {
            let value = params.value(index).filter(|&value| value != 0).unwrap_or(1);
            u16::try_from(value).unwrap_or(u16::MAX)
        };
        let (col, row) = (self.cursor.col, self.cursor.row);
        match (csi.private, csi.intermediates, csi.final_byte) {
            (None, [], b'H' | b'f') => self.move_to(count(1) - 1, count(0) - 1),
            (None, [], b'A') => self.move_to(col, row.saturating_sub(count(0))),
            (None, [], b'B' | b'e') => self.move_to(col, row.saturating_add(count(0))),
            (None, [], b'C' | b'a') => self.move_to(col.saturating_add(count(0)), row),
            (None, [], b'D') => self.move_to(col.saturating_sub(count(0)), row),
            (None, [], b'E') => self.move_to(0, row.saturating_add(count(0))),
            (None, [], b'F') => self.move_to(0, row.saturating_sub(count(0))),
            (None, [], b'G' | b'`') => self.move_to(count(0) - 1, row),
            (None, [], b'd') => self.move_to(col, count(0) - 1),
            (None, [], b'J') => self.erase_display(params.value(0).unwrap_or(0)),
            (None, [], b'K') => self.erase_line(params.value(0).unwrap_or(0)),
            (None, [], b'm') => select_graphic_rendition(&mut self.cursor.pen, params),
            (None, [], b'c') if params.value(0).unwrap_or(0) == 0 => {
                self.identified = true;
                self.replies.extend_from_slice(DEVICE_ATTRIBUTES);
            }
            (None, [], b'n') => match params.value(0) {
                Some(5) => self.replies.extend_from_slice(OPERATING_STATUS),
                Some(6) => self.report_cursor(false),
                _ => {}
            },
            (Some(b'?'), [], b'n') if params.value(0) == Some(6) => self.report_cursor(true),
            (Some(b'?'), [], b'h' | b'l') => {
                let modes = params.iter().filter_map(|param| param.value());
                for mode in modes.filter_map(|mode| u16::try_from(mode).ok()) {
                    self.set_mode(DecMode::new(mode), csi.final_byte == b'h');
                }
            }
            _ => {}
        }
    }

    /// Answers a cursor position report: `CSI row ; col R`, or with `?` for the DEC form.
    fn report_cursor(&mut self, dec: bool) {
        self.replies
            .extend_from_slice(if dec { b"\x1b[?" } else { b"\x1b[" });
        push_decimal(&mut self.replies, u64::from(self.cursor.row) + 1);
        self.replies.push(b';');
        push_decimal(&mut self.replies, u64::from(self.cursor.col) + 1);
        self.replies.push(b'R');
    }

    fn set_mode(&mut self, mode: DecMode, on: bool) {
        match mode {
            DecMode::AUTOWRAP => self.autowrap = on,
            DecMode::ALTERNATE_SCREEN if on => self.enter_alternate_screen(),
            DecMode::ALTERNATE_SCREEN => self.leave_alternate_screen(),
            DecMode::SYNCHRONIZED_OUTPUT if on => {
                if self.snapshot.is_none() {
                    self.snapshot = Some(Box::new(self.screen().clone()));
                }
            }
            DecMode::SYNCHRONIZED_OUTPUT => self.snapshot = None,
            _ => {}
        }
    }

    /// Moves the cursor to `col`, `row`, within the screen.
    fn move_to(&mut self, col: u16, row: u16) {
        self.cursor.col = col.min(self.geometry.cols - 1);
        self.cursor.row = row.min(self.geometry.rows - 1);
        self.cursor.pending_wrap = false;
    }

    /// Moves the cursor down a line, scrolling at the bottom.
    pub(super) fn linefeed(&mut self) {
        if self.cursor.row + 1 < self.geometry.rows {
            self.cursor.row += 1;
        } else {
            self.scroll_up(1);
        }
        self.cursor.pending_wrap = false;
    }

    /// Scrolls the screen up by `lines`, placements with the text.
    pub(super) fn scroll_up(&mut self, lines: u16) {
        let screen = self.screen_mut();
        screen.grid.scroll_up(lines);
        for image in &mut screen.store.images {
            for placement in &mut image.placements {
                if let Anchor::Cell { row, .. } = &mut placement.anchor {
                    *row = row.saturating_sub(i32::from(lines));
                }
            }
        }
    }

    fn erase_display(&mut self, mode: u32) {
        let (col, row, rows) = (self.cursor.col, self.cursor.row, self.geometry.rows);
        let cols = self.geometry.cols;
        let grid = &mut self.screen_mut().grid;
        match mode {
            0 => {
                grid.erase(row, col, cols);
                grid.erase_rows(row + 1, rows);
            }
            1 => {
                grid.erase_rows(0, row);
                grid.erase(row, 0, col + 1);
            }
            2 => {
                grid.erase_rows(0, rows);
                // Terminals remove the placements on screen, and free every image left
                // without placements, including those that never had any.
                let unplaced = clear_images(&mut self.screen_mut().store, false);
                if unplaced > 0 {
                    self.violate_in("CSI 2 J", Rule::ClearedUnplacedImages { count: unplaced });
                }
            }
            _ => return,
        }
        self.cursor.pending_wrap = false;
    }

    fn erase_line(&mut self, mode: u32) {
        let (col, row, cols) = (self.cursor.col, self.cursor.row, self.geometry.cols);
        let grid = &mut self.screen_mut().grid;
        match mode {
            0 => grid.erase(row, col, cols),
            1 => grid.erase(row, 0, col + 1),
            2 => grid.erase(row, 0, cols),
            _ => return,
        }
        self.cursor.pending_wrap = false;
    }

    /// Enters the alternate screen (`CSI ? 1049 h`), saving the cursor and clearing graphics.
    /// Keeps cursor position like xterm and Ghostty (kitty homes it).
    fn enter_alternate_screen(&mut self) {
        if self.saved_alternate.is_some() {
            return;
        }
        self.saved_alternate = Some(self.cursor);
        let rows = self.geometry.rows;
        let screen = self.screen_mut();
        screen.grid.erase_rows(0, rows);
        clear_images(&mut screen.store, true);
        self.cursor.pending_wrap = false;
    }

    /// Leaves the alternate screen (`CSI ? 1049 l`) and restores the cursor.
    fn leave_alternate_screen(&mut self) {
        if let Some(saved) = self.saved_alternate.take() {
            self.cursor = saved;
        }
    }

    pub(super) fn screen(&self) -> &Screen {
        if self.saved_alternate.is_some() {
            &self.alternate
        } else {
            &self.main
        }
    }

    pub(super) fn screen_mut(&mut self) -> &mut Screen {
        if self.saved_alternate.is_some() {
            &mut self.alternate
        } else {
            &mut self.main
        }
    }
}

/// Removes cell-anchored placements (all of them, or only on-screen ones when `all` is false)
/// and frees any images left with no placements. Returns how many were already unplaced.
fn clear_images(store: &mut Store, all: bool) -> usize {
    let unplaced = store
        .images
        .iter()
        .filter(|image| image.placements.is_empty())
        .count();
    for image in &mut store.images {
        image.placements.retain(|placement| match placement.anchor {
            Anchor::Virtual => true,
            Anchor::Cell { row, .. } => {
                !all && i64::from(row) + i64::from(placement.extent[1]) <= 0
            }
        });
    }
    store.remove_unplaced();
    unplaced
}
