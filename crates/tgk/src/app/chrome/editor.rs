//! Single-line text editor shared by the toolbar address bar, status prompt, and prompt dialogs.
//!
//! Supports shell/macOS editing shortcuts, Shift and pointer selection, copy/cut, and paste.
//! Newly created editors start with all text selected and scrolled to the beginning (matching
//! browser address bars and prompt dialogs), so typing immediately replaces the initial value
//! while moving the cursor keeps it.

use std::ops::Range;

use tgk_core::{Key, KeyEvent, KeyKind, KeypadKey, Modifiers};

use super::cells::{self, Layer, TextStyle};

/// Outcome of handling a key event in [`LineEditor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Edit {
    /// Handled by the editor (text, cursor, or selection may have changed).
    Edited,
    /// User pressed Enter to submit the line.
    Submit,
    /// User pressed Escape (or Ctrl+C with no selection) to cancel editing.
    Cancel,
    /// User copied or cut the selected text for the clipboard.
    Copy(String),
    /// Key was not handled by the editor.
    Ignored,
}

/// Cursor and selection positions in display cells relative to the visible viewport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Marks {
    /// Cell offset before which the cursor sits.
    pub(crate) cursor: u16,
    /// Cell range covered by the active selection, if any.
    pub(crate) selection: Option<Range<u16>>,
}

/// Visible slice of the edited line and its viewport-relative cursor/selection marks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct View {
    pub(crate) text: String,
    pub(crate) marks: Marks,
}

/// Cell styles used when drawing a [`LineEditor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Looks {
    pub(crate) text: TextStyle,
    pub(crate) cursor: TextStyle,
    pub(crate) selection: TextStyle,
}

/// Single-line text buffer with cursor, optional selection, and horizontal scroll state.
///
/// Positions are grapheme cluster indices (see [`cells::clusters`]), so the cursor moves and
/// deletes across accented letters and emoji sequences as single units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LineEditor {
    text: String,
    /// Byte offsets where each cluster starts in `text`, ending with `text.len()`.
    bounds: Vec<usize>,
    /// Cluster index of the cursor.
    cursor: usize,
    /// Cluster index where the selection starts (selection spans `anchor..cursor`).
    anchor: Option<usize>,
    /// True when the entire line was selected at once via [`select_all`](Self::select_all); keeps
    /// the scroll offset pinned to the start of the line while that selection remains active.
    whole: bool,
    /// Index of the first visible cluster.
    scroll: usize,
}

impl LineEditor {
    /// Creates an editor pre-filled with `text` (control characters stripped) and all selected.
    pub(crate) fn new(text: &str) -> Self {
        let text: String = text.chars().filter(|ch| !ch.is_control()).collect();
        let mut line = Self {
            bounds: bounds(&text),
            text,
            cursor: 0,
            anchor: None,
            whole: false,
            scroll: 0,
        };
        line.select_all();
        line
    }

    pub(crate) fn text(&self) -> String {
        self.text.clone()
    }

    fn len(&self) -> usize {
        self.bounds.len() - 1
    }

    fn slice(&self, range: Range<usize>) -> &str {
        &self.text[self.bounds[range.start]..self.bounds[range.end]]
    }

    fn cluster(&self, at: usize) -> &str {
        self.slice(at..at + 1)
    }

    fn width(&self, at: usize) -> usize {
        usize::from(cells::width(self.cluster(at)))
    }

    fn is_word(&self, at: usize) -> bool {
        at < self.len() && self.cluster(at).chars().next().is_some_and(is_word)
    }

    /// Replaces `range` with `text` and moves the cursor after the inserted text.
    fn replace(&mut self, range: Range<usize>, text: &str) {
        let start = self.bounds[range.start];
        self.text.replace_range(start..self.bounds[range.end], text);
        self.bounds = bounds(&self.text);
        // Inserted text can merge with a neighboring cluster, such as a skin tone typed after an
        // emoji.
        let end = start + text.len();
        self.cursor = self.bounds.partition_point(|&bound| bound < end);
    }

    /// Returns the selected cluster range, if non-empty.
    pub(crate) fn selection(&self) -> Option<Range<usize>> {
        let anchor = self.anchor?;
        (anchor != self.cursor).then(|| anchor.min(self.cursor)..anchor.max(self.cursor))
    }

    /// Returns the currently selected substring, if any.
    pub(crate) fn selected_text(&self) -> Option<String> {
        self.selection()
            .map(|selection| self.slice(selection).to_owned())
    }

    /// Selects the entire line and keeps the viewport pinned to the start.
    pub(crate) fn select_all(&mut self) {
        self.cursor = self.len();
        self.anchor = (self.len() > 0).then_some(0);
        self.whole = true;
    }

    /// Deletes the active selection and moves the cursor to its start. Returns `true` if text was
    /// removed.
    fn delete_selection(&mut self) -> bool {
        let Some(selection) = self.selection() else {
            self.anchor = None;
            return false;
        };
        self.replace(selection, "");
        self.anchor = None;
        true
    }

    /// Inserts `text` at the cursor (replacing any selection). Newlines and tabs become spaces;
    /// other control characters are dropped.
    pub(crate) fn insert(&mut self, text: &str) {
        self.delete_selection();
        let inserted: String = text
            .chars()
            .filter_map(|ch| match ch {
                '\n' | '\r' | '\t' => Some(' '),
                ch if ch.is_control() => None,
                ch => Some(ch),
            })
            .collect();
        self.replace(self.cursor..self.cursor, &inserted);
    }

    /// Applies a keyboard event to the editor.
    pub(crate) fn key(&mut self, key: &KeyEvent) -> Edit {
        if key.kind == KeyKind::Release {
            return Edit::Ignored;
        }
        let modifiers = key.modifiers.without_locks();
        let shift = modifiers.contains(Modifiers::SHIFT);
        let held = Modifiers::from_bits(modifiers.bits() & !Modifiers::SHIFT.bits());
        let word = held.contains(Modifiers::CTRL) || held.contains(Modifiers::ALT);
        // Super/Cmd on macOS: jump to line ends, select all, copy/cut.
        let command = held == Modifiers::SUPER;
        let ctrl = |c: char| key.key == Key::Char(c) && modifiers == Modifiers::CTRL;
        let alt = |c: char| key.key == Key::Char(c) && held == Modifiers::ALT;
        // Without Shift, moving out of a selection collapses it to the corresponding edge first
        // (Left/Right stop at that edge; word jumps continue from it).
        let selected = self.selection().filter(|_| !shift);
        let (start, end) = selected
            .as_ref()
            .map_or((self.cursor, self.cursor), |selection| {
                (selection.start, selection.end)
            });
        let back = if selected.is_some() {
            start
        } else {
            start.saturating_sub(1)
        };
        let on = if selected.is_some() {
            end
        } else {
            (end + 1).min(self.len())
        };
        let target = match key.key {
            Key::Left if command => Some(0),
            Key::Left if word => Some(self.word_start(start)),
            Key::Left => Some(back),
            Key::Right if command => Some(self.len()),
            Key::Right if word => Some(self.word_end(end)),
            Key::Right => Some(on),
            Key::Home => Some(0),
            Key::End => Some(self.len()),
            // Readline/macOS word motion (also what Ghostty sends for Option+Left/Right).
            _ if alt('b') => Some(self.word_start(start)),
            _ if alt('f') => Some(self.word_end(end)),
            _ if ctrl('a') => Some(0),
            _ if ctrl('e') => Some(self.len()),
            _ if ctrl('b') => Some(back),
            _ if ctrl('f') => Some(on),
            _ => None,
        };
        if let Some(target) = target {
            self.move_to(target, shift);
            return Edit::Edited;
        }
        match key.key {
            Key::Enter | Key::Keypad(KeypadKey::Enter) => return Edit::Submit,
            Key::Escape => return Edit::Cancel,
            Key::Char('a') if command => self.select_all(),
            // Copy/cut via Cmd or Ctrl; Ctrl+C with no selection cancels the line.
            Key::Char(c @ ('c' | 'x')) if command || ctrl(c) => {
                let Some(text) = self.selected_text() else {
                    return if ctrl('c') {
                        Edit::Cancel
                    } else {
                        Edit::Edited
                    };
                };
                if c == 'x' {
                    self.delete_selection();
                }
                return Edit::Copy(text);
            }
            Key::Backspace | Key::Delete if self.delete_selection() => {}
            _ if (ctrl('u') || ctrl('k') || ctrl('w')) && self.delete_selection() => {}
            Key::Backspace if command => self.delete_to(0),
            Key::Backspace if word => self.delete_to(self.word_start(self.cursor)),
            Key::Backspace => self.delete_to(self.cursor.saturating_sub(1)),
            Key::Delete if word => self.replace(self.cursor..self.word_end(self.cursor), ""),
            Key::Delete => self.replace(self.cursor..(self.cursor + 1).min(self.len()), ""),
            _ if ctrl('u') => self.delete_to(0),
            _ if ctrl('k') => self.replace(self.cursor..self.len(), ""),
            _ if ctrl('w') => self.delete_to(self.word_start(self.cursor)),
            _ => match typed(key) {
                Some(text) => self.insert(&text),
                None => return Edit::Ignored,
            },
        }
        Edit::Edited
    }

    /// Moves the cursor to `target`, extending the selection if `select` is `true` or clearing it
    /// otherwise.
    fn move_to(&mut self, target: usize, select: bool) {
        self.whole = false;
        if select {
            self.anchor.get_or_insert(self.cursor);
        } else {
            self.anchor = None;
        }
        self.cursor = target;
    }

    fn delete_to(&mut self, start: usize) {
        self.replace(start..self.cursor, "");
    }

    fn word_start(&self, mut at: usize) -> usize {
        while at > 0 && !self.is_word(at - 1) {
            at -= 1;
        }
        while at > 0 && self.is_word(at - 1) {
            at -= 1;
        }
        at
    }

    fn word_end(&self, mut at: usize) -> usize {
        while at < self.len() && !self.is_word(at) {
            at += 1;
        }
        while at < self.len() && self.is_word(at) {
            at += 1;
        }
        at
    }

    /// Handles a pointer click `cells` into the viewport: single-click places the cursor (or
    /// extends selection if `extend` is `true`), double-click selects the word/separator run, and
    /// triple-click selects the whole line.
    pub(crate) fn press(&mut self, cells: f32, clicks: u32, extend: bool) {
        self.whole = false;
        match clicks {
            0 | 1 if extend => {
                self.drag(cells);
            }
            0 | 1 => {
                self.cursor = self.edge_at(cells);
                self.anchor = None;
            }
            2 => {
                // Clamp clicks past the end to the last character.
                let pressed = self.char_at(cells).min(self.len().saturating_sub(1));
                let kind = self.is_word(pressed);
                let mut start = pressed.min(self.len());
                while start > 0 && self.is_word(start - 1) == kind {
                    start -= 1;
                }
                let mut end = start;
                while end < self.len() && self.is_word(end) == kind {
                    end += 1;
                }
                self.anchor = Some(start);
                self.cursor = end;
            }
            _ => self.select_all(),
        }
    }

    /// Extends the selection to the character boundary nearest `cells` into the viewport. Returns
    /// `true` if the selection changed.
    pub(crate) fn drag(&mut self, cells: f32) -> bool {
        self.whole = false;
        let before = (self.anchor, self.cursor);
        self.anchor.get_or_insert(self.cursor);
        self.cursor = self.edge_at(cells);
        (self.anchor, self.cursor) != before
    }

    /// Returns the character boundary index nearest `cells` into the viewport.
    pub(crate) fn edge_at(&self, cells: f32) -> usize {
        self.position(cells, 0.5)
    }

    /// Returns the cluster index covering `cells` into the viewport, or `len()` past the end.
    fn char_at(&self, cells: f32) -> usize {
        self.position(cells, 1.0)
    }

    /// Finds the first visible character whose `share` fraction lies past `cells`.
    fn position(&self, cells: f32, share: f32) -> usize {
        let mut edge = 0.0;
        for index in self.scroll..self.len() {
            let width = f32::from(cells::width(self.cluster(index)));
            if cells < edge + width * share {
                return index;
            }
            edge += width;
        }
        self.len()
    }

    /// Adjusts `scroll` minimally to keep the cursor inside `cols` cells (reserving one cell for a
    /// cursor at the end of the line) in `O(cols)` time. When the whole line was selected at once,
    /// stays pinned to offset 0.
    fn scroll(&mut self, cols: usize) {
        if self.whole && self.selection() == Some(0..self.len()) {
            self.scroll = 0;
            return;
        }
        // Earliest scroll offset that still keeps the cursor inside `cols`.
        let (mut start, mut before) = (self.cursor, 0);
        while start > 0 && before + self.width(start - 1) < cols {
            before += self.width(start - 1);
            start -= 1;
        }
        self.scroll = self.scroll.clamp(start, self.cursor);
        let mut after = 0;
        for at in self.scroll..self.len() {
            after += self.width(at);
            if after >= cols {
                return;
            }
        }
        while self.scroll > 0 && after + self.width(self.scroll - 1) < cols {
            after += self.width(self.scroll - 1);
            self.scroll -= 1;
        }
    }

    /// Returns the display-cell offset of character boundary `index` within a `cols`-wide viewport.
    fn edge(&self, index: usize, cols: usize) -> u16 {
        let mut cell = 0;
        for at in self.scroll..index {
            let next = cell + self.width(at);
            if next > cols {
                break;
            }
            cell = next;
        }
        u16::try_from(cell).unwrap_or(u16::MAX)
    }

    /// Scrolls to keep the cursor within `cols` cells and returns the cursor/selection marks.
    pub(crate) fn marks(&mut self, cols: u16) -> Marks {
        let cols = usize::from(cols.max(1));
        self.scroll(cols);
        let selection = self.selection().and_then(|selection| {
            let (start, end) = (
                self.edge(selection.start, cols),
                self.edge(selection.end, cols),
            );
            (end > start).then_some(start..end)
        });
        Marks {
            cursor: self.edge(self.cursor, cols),
            selection,
        }
    }

    /// Scrolls to keep the cursor within `cols` cells and returns the visible text and marks.
    pub(crate) fn view(&mut self, cols: u16) -> View {
        let marks = self.marks(cols);
        let mut end = self.scroll;
        let mut used = 0;
        while end < self.len() {
            used += self.width(end);
            if used > usize::from(cols.max(1)) {
                break;
            }
            end += 1;
        }
        View {
            text: self.slice(self.scroll..end).to_owned(),
            marks,
        }
    }

    /// Draws the editor into `cols` cells starting at `(col, row)`, highlighting either the
    /// active selection or the cursor cell.
    pub(crate) fn draw(&mut self, layer: &mut Layer, col: u16, row: u16, cols: u16, looks: Looks) {
        if cols == 0 {
            return;
        }
        layer.fill(col, row, cols, ' ', looks.text);
        let View { text, marks } = self.view(cols);
        layer.text(col, row, cols, &text, looks.text);
        if let (Some(cells), Some(selection)) = (marks.selection, self.selection()) {
            let selected = self.slice(selection.start.max(self.scroll)..selection.end);
            layer.text(
                col + cells.start,
                row,
                cells.end - cells.start,
                selected,
                looks.selection,
            );
            return;
        }
        let at = marks.cursor.min(cols - 1);
        // Highlight the next visible cluster under the cursor (both cells if wide).
        let under = (self.cursor..self.len())
            .map(|at| self.cluster(at))
            .find(|cluster| cells::width(cluster) > 0)
            .unwrap_or(" ");
        layer.text(col + at, row, cols - at, under, looks.cursor);
    }
}

/// Extracts printable text typed by `key`, ignoring Ctrl/Alt/Super chords.
fn typed(key: &KeyEvent) -> Option<String> {
    let modifiers = key.modifiers.without_locks();
    if modifiers.contains(Modifiers::CTRL)
        || modifiers.contains(Modifiers::ALT)
        || modifiers.contains(Modifiers::SUPER)
    {
        return None;
    }
    if let Some(text) = key.text.as_ref().filter(|text| !text.is_empty()) {
        return Some(text.clone());
    }
    let Key::Char(c) = key.key else {
        return None;
    };
    let c = if modifiers.contains(Modifiers::SHIFT) {
        key.shifted_char().unwrap_or(c)
    } else {
        c
    };
    Some(c.to_string())
}

fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// Returns the starting byte offset of each grapheme cluster in `text`, ending with `text.len()`.
fn bounds(text: &str) -> Vec<usize> {
    let mut bounds = Vec::with_capacity(text.len() + 1);
    bounds.push(0);
    let mut end = 0;
    for cluster in cells::clusters(text) {
        end += cluster.len();
        bounds.push(end);
    }
    bounds
}

#[cfg(test)]
mod tests {
    use tgk_core::GridSize;

    use super::*;

    fn press(key: Key, modifiers: Modifiers) -> KeyEvent {
        KeyEvent::press(key, modifiers)
    }

    fn typing(text: &str) -> impl Iterator<Item = KeyEvent> + '_ {
        text.chars()
            .map(|c| press(Key::Char(c), Modifiers::NONE).with_text(c))
    }

    #[test]
    fn the_text_a_line_opens_with_is_replaced_by_what_is_typed_first() {
        let mut line = LineEditor::new("example.com");
        for key in typing("kitty.org") {
            line.key(&key);
        }
        assert_eq!(line.text(), "kitty.org");
        // Paste, Backspace, and Ctrl+U also replace the initial selection.
        let mut line = LineEditor::new("example.com");
        line.insert("a.b");
        assert_eq!(line.text(), "a.b");
        for key in [
            press(Key::Backspace, Modifiers::NONE),
            press(Key::Char('u'), Modifiers::CTRL),
        ] {
            let mut line = LineEditor::new("example.com");
            assert_eq!(line.key(&key), Edit::Edited);
            assert_eq!(line.text(), "");
        }
        // Moving the cursor keeps the text: Left jumps to start, Right/End to end.
        let mut line = LineEditor::new("example.com");
        line.key(&press(Key::Left, Modifiers::NONE));
        line.key(&press(Key::Char('w'), Modifiers::NONE).with_text("w"));
        assert_eq!(line.text(), "wexample.com");
        let mut line = LineEditor::new("example.com");
        line.key(&press(Key::End, Modifiers::NONE));
        line.key(&press(Key::Char('/'), Modifiers::NONE).with_text("/"));
        assert_eq!(line.text(), "example.com/");
        // Pressing Enter submits the initial text unchanged.
        let mut line = LineEditor::new("example.com");
        assert_eq!(line.key(&press(Key::Enter, Modifiers::NONE)), Edit::Submit);
        assert_eq!(line.text(), "example.com");
    }

    #[test]
    fn keys_edit_the_line_as_in_a_shell() {
        let mut line = LineEditor::new("example.com");
        line.key(&press(Key::End, Modifiers::NONE));
        for key in typing("/x") {
            assert_eq!(line.key(&key), Edit::Edited);
        }
        assert_eq!(line.text(), "example.com/x");
        line.key(&press(Key::Backspace, Modifiers::NONE));
        line.key(&press(Key::Home, Modifiers::NONE));
        line.key(&press(Key::Char('a'), Modifiers::NONE).with_text("https://"));
        assert_eq!(line.text(), "https://example.com/");
        // Word by word.
        line.key(&press(Key::End, Modifiers::NONE));
        line.key(&press(Key::Left, Modifiers::ALT));
        assert_eq!(line.cursor, "https://example.".len());
        line.key(&press(Key::Backspace, Modifiers::CTRL));
        assert_eq!(line.text(), "https://com/");
        line.key(&press(Key::Char('k'), Modifiers::CTRL));
        assert_eq!(line.text(), "https://");
        line.key(&press(Key::Char('u'), Modifiers::CTRL));
        assert_eq!(line.text(), "");
        // Keys without explicit `text` fall back to the key char (applying Shift).
        line.key(&press(Key::Char('a'), Modifiers::SHIFT));
        line.key(&press(Key::Char('1'), Modifiers::SHIFT).with_kind(KeyKind::Repeat));
        assert_eq!(line.text(), "A1");
        assert_eq!(
            line.key(&press(Key::Char('1'), Modifiers::SHIFT).with_kind(KeyKind::Release)),
            Edit::Ignored
        );
        assert_eq!(
            line.key(&press(Key::Char('g'), Modifiers::CTRL)),
            Edit::Ignored
        );
        assert_eq!(line.key(&press(Key::F(1), Modifiers::NONE)), Edit::Ignored);
        assert_eq!(line.key(&press(Key::Enter, Modifiers::NONE)), Edit::Submit);
        assert_eq!(line.key(&press(Key::Escape, Modifiers::NONE)), Edit::Cancel);
        assert_eq!(
            line.key(&press(Key::Char('c'), Modifiers::CTRL)),
            Edit::Cancel
        );
    }

    #[test]
    fn keys_edit_the_line_as_in_a_text_field_on_a_mac() {
        let command = Modifiers::SUPER;
        let mut line = LineEditor::new("example.com/a/b");
        line.key(&press(Key::Left, command));
        line.key(&press(Key::Char('h'), Modifiers::NONE).with_text("h"));
        assert_eq!(line.text(), "hexample.com/a/b");
        line.key(&press(Key::Right, command));
        assert_eq!(line.cursor, line.len());
        // Option+Left/Right (as Ghostty encodes them) and Option+Delete.
        line.key(&press(Key::Char('b'), Modifiers::ALT));
        assert_eq!(line.cursor, "hexample.com/a/".len());
        line.key(&press(Key::Char('b'), Modifiers::ALT));
        line.key(&press(Key::Char('f'), Modifiers::ALT));
        assert_eq!(line.cursor, "hexample.com/a".len());
        line.key(&press(Key::Delete, Modifiers::ALT));
        assert_eq!(line.text(), "hexample.com/a");
        line.key(&press(Key::Left, Modifiers::ALT));
        line.key(&press(Key::Backspace, command));
        assert_eq!(line.text(), "a");
        // Cmd+A selects all so subsequent typing replaces the line.
        assert_eq!(line.key(&press(Key::Char('a'), command)), Edit::Edited);
        line.key(&press(Key::Char('x'), Modifiers::NONE).with_text("x"));
        assert_eq!(line.text(), "x");
        let mut empty = LineEditor::new("");
        empty.key(&press(Key::Char('a'), command));
        assert_eq!(empty.selection(), None);
    }

    #[test]
    fn shift_selects_as_the_cursor_moves_and_the_selection_is_copied_or_cut() {
        let shift = Modifiers::SHIFT;
        let mut line = LineEditor::new("example.com/path");
        line.key(&press(Key::End, Modifiers::NONE));
        line.key(&press(Key::Left, shift));
        line.key(&press(Key::Left, shift));
        assert_eq!(line.selected_text().as_deref(), Some("th"));
        // By words, and to the line's start.
        line.key(&press(Key::Left, shift | Modifiers::ALT));
        assert_eq!(line.selected_text().as_deref(), Some("path"));
        line.key(&press(Key::Char('b'), shift | Modifiers::ALT));
        assert_eq!(line.selected_text().as_deref(), Some("com/path"));
        line.key(&press(Key::Home, shift));
        assert_eq!(line.selected_text().as_deref(), Some("example.com/path"));
        // Back over where it started.
        line.key(&press(Key::Right, shift | Modifiers::SUPER));
        assert_eq!(line.selection(), None);
        line.key(&press(Key::Left, shift));
        let command = Modifiers::SUPER;
        assert_eq!(
            line.key(&press(Key::Char('c'), command)),
            Edit::Copy("h".to_owned())
        );
        assert_eq!(line.text(), "example.com/path");
        assert_eq!(
            line.key(&press(Key::Char('x'), command)),
            Edit::Copy("h".to_owned())
        );
        assert_eq!(line.text(), "example.com/pat");
        // Nothing selected, nothing copied.
        assert_eq!(line.key(&press(Key::Char('c'), command)), Edit::Edited);
        // Moving without Shift collapses the selection to its corresponding edge.
        line.key(&press(Key::Home, shift));
        line.key(&press(Key::Right, Modifiers::NONE));
        assert_eq!((line.selection(), line.cursor), (None, 15));
        line.key(&press(Key::Left, shift));
        line.key(&press(Key::Left, shift));
        line.key(&press(Key::Left, Modifiers::NONE));
        assert_eq!((line.selection(), line.cursor), (None, 13));
        // Cmd and word moves without Shift jump from the selection edge on that side.
        line.key(&press(Key::Left, shift));
        line.key(&press(Key::Left, command));
        assert_eq!((line.selection(), line.cursor), (None, 0));
        line.key(&press(Key::End, Modifiers::NONE));
        line.key(&press(Key::Left, shift));
        line.key(&press(Key::Left, shift));
        line.key(&press(Key::Right, command));
        assert_eq!((line.selection(), line.cursor), (None, 15));
        line.key(&press(Key::Left, shift));
        line.key(&press(Key::Left, shift));
        line.key(&press(Key::Left, Modifiers::ALT));
        assert_eq!(
            (line.selection(), line.cursor),
            (None, 12),
            "start of \"pat\""
        );
        line.key(&press(Key::Right, shift));
        line.key(&press(Key::Right, Modifiers::ALT));
        assert_eq!((line.selection(), line.cursor), (None, 15));
        // Typing replaces the selection; Backspace deletes it.
        line.key(&press(Key::Left, Modifiers::NONE));
        line.key(&press(Key::Left, Modifiers::NONE));
        line.key(&press(Key::End, shift));
        line.key(&press(Key::Char('/'), Modifiers::NONE).with_text("/"));
        assert_eq!(line.text(), "example.com/p/");
        line.key(&press(Key::Left, shift));
        line.key(&press(Key::Left, shift));
        line.key(&press(Key::Backspace, Modifiers::NONE));
        assert_eq!(line.text(), "example.com/");
        // Ctrl+C/X copy/cut when a selection exists; Ctrl+C cancels when nothing is selected.
        let ctrl = Modifiers::CTRL;
        line.key(&press(Key::Left, shift));
        assert_eq!(
            line.key(&press(Key::Char('c'), ctrl)),
            Edit::Copy("/".to_owned())
        );
        assert_eq!(
            line.key(&press(Key::Char('x'), ctrl)),
            Edit::Copy("/".to_owned())
        );
        assert_eq!(line.text(), "example.com");
        assert_eq!(line.key(&press(Key::Char('x'), ctrl)), Edit::Edited);
        assert_eq!(line.key(&press(Key::Char('c'), ctrl)), Edit::Cancel);
    }

    #[test]
    fn the_pointer_places_the_cursor_and_selects() {
        let mut line = LineEditor::new("go to example.com");
        line.view(40);
        // At the edge nearest the press.
        line.press(1.6, 1, false);
        assert_eq!((line.selection(), line.cursor), (None, 2));
        line.press(2.4, 1, false);
        assert_eq!(line.cursor, 2);
        line.press(2.6, 1, false);
        assert_eq!(line.cursor, 3);
        line.press(99.0, 1, false);
        assert_eq!(line.cursor, line.len());
        line.press(2.0, 1, false);
        line.drag(4.6);
        assert_eq!(line.selected_text().as_deref(), Some(" to"));
        line.press(0.9, 1, true);
        assert_eq!(line.selected_text().as_deref(), Some("o"));
        // Double-click selects a word or punctuation run; triple-click selects the whole line.
        line.press(8.5, 2, false);
        assert_eq!(line.selected_text().as_deref(), Some("example"));
        line.press(12.9, 2, false);
        assert_eq!(line.selected_text().as_deref(), Some("example"));
        line.press(13.1, 2, false);
        assert_eq!(line.selected_text().as_deref(), Some("."));
        line.press(4.5, 2, false);
        assert_eq!(line.selected_text().as_deref(), Some("to"));
        line.press(0.0, 3, false);
        assert_eq!(line.selected_text().as_deref(), Some("go to example.com"));
        // Double-clicking past the end selects the last word.
        line.press(30.0, 2, false);
        assert_eq!(line.selected_text().as_deref(), Some("com"));
        // Double-width characters span two cells.
        let mut wide = LineEditor::new("日本x");
        wide.view(10);
        for (cells, edge) in [(0.9, 0), (1.1, 1), (4.4, 2), (4.6, 3)] {
            wide.press(cells, 1, false);
            assert_eq!(wide.cursor, edge, "{cells}");
        }
    }

    #[test]
    fn pastes_go_in_at_the_cursor_on_one_line() {
        let mut line = LineEditor::new("ab");
        line.key(&press(Key::End, Modifiers::NONE));
        line.key(&press(Key::Left, Modifiers::NONE));
        line.insert("1\n2\t3\u{7}");
        assert_eq!(line.text(), "a1 2 3b");
        line.key(&press(Key::Delete, Modifiers::NONE));
        assert_eq!(line.text(), "a1 2 3");
        assert_eq!(LineEditor::new("a\u{1b}b").text(), "ab");
    }

    #[test]
    fn the_view_scrolls_as_little_as_keeps_the_cursor_in_it() {
        let mut line = LineEditor::new("abcdefghij");
        // Select-all stays pinned to the start; Shift+End scrolls to show the cursor.
        let view = line.view(6);
        assert_eq!(view.text, "abcdef");
        assert_eq!((view.marks.cursor, view.marks.selection), (6, Some(0..6)));
        line.key(&press(Key::Home, Modifiers::NONE));
        line.key(&press(Key::End, Modifiers::SHIFT));
        let view = line.view(6);
        assert_eq!(
            (view.text.as_str(), view.marks.selection),
            ("fghij", Some(0..5))
        );
        line.key(&press(Key::Char('a'), Modifiers::SUPER));
        assert_eq!(line.view(6).text, "abcdef");
        // Cursor at end reserves a trailing cell.
        line.key(&press(Key::End, Modifiers::NONE));
        let view = line.view(6);
        assert_eq!((view.text.as_str(), view.marks.cursor), ("fghij", 5));
        // Moving left keeps the scroll offset until the cursor hits the left edge.
        for _ in 0..5 {
            line.key(&press(Key::Left, Modifiers::NONE));
        }
        let view = line.view(6);
        assert_eq!((view.text.as_str(), view.marks.cursor), ("fghij", 0));
        line.key(&press(Key::Left, Modifiers::NONE));
        let view = line.view(6);
        assert_eq!((view.text.as_str(), view.marks.cursor), ("efghij", 0));
        line.key(&press(Key::Home, Modifiers::NONE));
        assert_eq!(line.view(6).text, "abcdef");
        // Deleting at the end pulls earlier text back into view.
        line.key(&press(Key::End, Modifiers::NONE));
        line.view(6);
        for _ in 0..4 {
            line.key(&press(Key::Backspace, Modifiers::NONE));
        }
        let view = line.view(6);
        assert_eq!((view.text.as_str(), view.marks.cursor), ("bcdef", 5));
        line.key(&press(Key::Home, Modifiers::NONE));
        assert_eq!(line.view(6).text, "abcdef");
        // Selections extending outside the viewport are clipped to it.
        line.key(&press(Key::End, Modifiers::SHIFT));
        let view = line.view(4);
        assert_eq!(
            (view.text.as_str(), view.marks.selection),
            ("def", Some(0..3))
        );
        line.key(&press(Key::End, Modifiers::NONE));
        line.key(&press(Key::Left, Modifiers::SHIFT));
        let view = line.view(4);
        assert_eq!(
            (view.text.as_str(), view.marks.selection),
            ("def", Some(2..3))
        );
    }

    #[test]
    fn a_long_line_is_viewed_by_the_cells_in_view() {
        // Verify viewing a large data URL scales with viewport width, not total line length.
        let long = format!("data:text/html,{}", "x".repeat(200_000));
        let mut line = LineEditor::new(&long);
        let view = line.view(40);
        assert_eq!(view.text, format!("data:text/html,{}", "x".repeat(25)));
        assert_eq!((view.marks.cursor, view.marks.selection), (40, Some(0..40)));
        line.key(&press(Key::End, Modifiers::NONE));
        let view = line.view(40);
        assert_eq!((view.text, view.marks.cursor), ("x".repeat(39), 39));
    }

    #[test]
    fn the_line_is_drawn_with_its_cursor_or_its_selection() {
        let cursor = TextStyle::new().reverse();
        let looks = Looks {
            text: TextStyle::default(),
            cursor,
            selection: cursor,
        };
        let shown = |layer: &Layer| -> String {
            (0..6)
                .map(|col| layer.cell(col, 0).map_or('?', |cell| cell.ch))
                .collect()
        };
        let mut layer = Layer::new(GridSize::new(6, 1));
        let mut line = LineEditor::new("abcdefghij");
        line.draw(&mut layer, 0, 0, 6, looks);
        assert_eq!(shown(&layer), "abcdef");
        assert_eq!(layer.cell(0, 0).map(|cell| cell.style), Some(cursor));
        assert_eq!(layer.cell(5, 0).map(|cell| cell.style), Some(cursor));
        line.key(&press(Key::End, Modifiers::NONE));
        line.draw(&mut layer, 0, 0, 6, looks);
        assert_eq!(shown(&layer), "fghij ");
        assert_eq!(
            layer.cell(0, 0).map(|cell| cell.style),
            Some(TextStyle::default())
        );
        assert_eq!(layer.cell(5, 0).map(|cell| cell.style), Some(cursor));
        let mut layer = Layer::new(GridSize::new(6, 1));
        let mut line = LineEditor::new("abc");
        line.key(&press(Key::Home, Modifiers::NONE));
        line.draw(&mut layer, 0, 0, 6, looks);
        assert_eq!(
            layer.cell(0, 0).map(|cell| (cell.ch, cell.style)),
            Some(('a', cursor))
        );
        // A wide character under the cursor highlights both of its cells.
        let mut line = LineEditor::new("日x");
        line.key(&press(Key::Home, Modifiers::NONE));
        line.draw(&mut layer, 0, 0, 6, looks);
        assert_eq!(layer.row_text(0), "日\0x");
        assert_eq!(layer.cell(1, 0).map(|cell| cell.style), Some(cursor));
        // On a zero-width character, the cursor highlights the next visible character.
        let mut line = LineEditor::new("a\u{ad}b");
        line.key(&press(Key::Home, Modifiers::NONE));
        line.key(&press(Key::Right, Modifiers::NONE));
        line.draw(&mut layer, 0, 0, 6, looks);
        assert_eq!(
            layer.cell(1, 0).map(|cell| (cell.ch, cell.style)),
            Some(('b', cursor))
        );
    }

    #[test]
    fn an_emoji_sequence_is_edited_as_one_character() {
        let mut line = LineEditor::new("a👍🏽b");
        line.key(&press(Key::End, Modifiers::NONE));
        line.key(&press(Key::Left, Modifiers::NONE));
        line.key(&press(Key::Left, Modifiers::NONE));
        assert_eq!(line.cursor, 1);
        line.key(&press(Key::Delete, Modifiers::NONE));
        assert_eq!(line.text(), "ab");
        // Typing a skin tone right after an emoji merges into the same cluster.
        line.insert("👍");
        line.insert("🏽");
        assert_eq!((line.text().as_str(), line.cursor), ("a👍🏽b", 2));
        assert_eq!(line.view(10).marks.cursor, 3);
        line.key(&press(Key::Left, Modifiers::SHIFT));
        assert_eq!(line.selected_text().as_deref(), Some("👍🏽"));
        line.key(&press(Key::Backspace, Modifiers::NONE));
        assert_eq!(line.text(), "ab");
    }
}
