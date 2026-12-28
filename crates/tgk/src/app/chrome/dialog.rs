//! Modal dialogs (alerts, confirmations, and prompts) rendered as text-cell boxes over content.

use tgk_core::{
    CellPos, CellRect, Dialog, DialogAnswer, DialogKind, GridSize, Key, KeyEvent, KeyKind,
    KeypadKey, Modifiers,
};

use super::Palette;
use super::cells::{self, Layer};
use super::editor::{Edit, LineEditor, Looks};
use crate::app::surface::SurfaceId;

/// Maximum wrapped message width in columns.
const MAX_TEXT_COLS: u16 = 64;

/// Minimum wrapped message width in columns.
const MIN_TEXT_COLS: u16 = 24;

/// Result of handling a key event in an active dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DialogKey {
    /// The user accepted or canceled the dialog.
    Answered(DialogAnswer),
    /// The user copied or cut text from a prompt input field.
    Copy(String),
    /// The event was handled internally (or ignored).
    Nothing,
}

/// An active modal dialog box.
#[derive(Debug)]
pub(crate) struct DialogBox {
    /// Surface that requested this dialog.
    pub(crate) owner: SurfaceId,
    /// `true` for confirmations and prompts; `false` for alerts.
    cancelable: bool,
    message: String,
    /// Single-line editor for prompt dialogs.
    field: Option<LineEditor>,
    /// Whether the Cancel button currently has focus instead of OK.
    cancel_focused: bool,
    /// Last rendered button rectangles (`[OK, Cancel]`) for pointer hit-testing.
    buttons: [Option<CellRect>; 2],
}

impl DialogBox {
    pub(crate) fn new(owner: SurfaceId, dialog: Dialog) -> Self {
        let field = match &dialog.kind {
            DialogKind::Prompt { default } => Some(LineEditor::new(default)),
            _ => None,
        };
        Self {
            owner,
            cancelable: !matches!(dialog.kind, DialogKind::Alert),
            message: dialog.message,
            field,
            cancel_focused: false,
            buttons: [None, None],
        }
    }

    fn accept(&self) -> DialogAnswer {
        DialogAnswer::Accept(
            self.field
                .as_ref()
                .map_or_else(String::new, LineEditor::text),
        )
    }

    /// Handles a key event: Enter submits the focused button, Escape cancels, Ctrl+C copies a
    /// prompt selection or cancels, Tab/arrows switch buttons, and other keys edit prompt text.
    pub(crate) fn key(&mut self, key: &KeyEvent) -> DialogKey {
        if key.kind == KeyKind::Release {
            return DialogKey::Nothing;
        }
        let modifiers = key.modifiers.without_locks();
        let answer = match key.key {
            Key::Enter | Key::Keypad(KeypadKey::Enter) if self.cancel_focused => {
                DialogAnswer::Cancel
            }
            Key::Enter | Key::Keypad(KeypadKey::Enter) => self.accept(),
            Key::Escape => DialogAnswer::Cancel,
            Key::Tab if self.cancelable => {
                self.cancel_focused = !self.cancel_focused;
                return DialogKey::Nothing;
            }
            Key::Left | Key::Right if self.cancelable && self.field.is_none() => {
                self.cancel_focused = key.key == Key::Right;
                return DialogKey::Nothing;
            }
            _ => {
                if let Some(field) = self.field.as_mut() {
                    match field.key(key) {
                        Edit::Submit => self.accept(),
                        Edit::Cancel => DialogAnswer::Cancel,
                        Edit::Copy(text) => return DialogKey::Copy(text),
                        Edit::Edited | Edit::Ignored => return DialogKey::Nothing,
                    }
                } else if key.key == Key::Char('c') && modifiers == Modifiers::CTRL {
                    DialogAnswer::Cancel
                } else if modifiers.is_empty() {
                    // Support `y`/`n` shortcuts on confirmation dialogs.
                    match key.key {
                        Key::Char('y') if self.cancelable => self.accept(),
                        Key::Char('n') if self.cancelable => DialogAnswer::Cancel,
                        _ => return DialogKey::Nothing,
                    }
                } else {
                    return DialogKey::Nothing;
                }
            }
        };
        DialogKey::Answered(answer)
    }

    /// Pastes text into the prompt input field, if this is a prompt dialog.
    pub(crate) fn paste(&mut self, text: &str) {
        if let Some(field) = self.field.as_mut() {
            field.insert(text);
        }
    }

    /// Handles a pointer click at `at`, returning an answer if a button was clicked.
    pub(crate) fn press(&mut self, at: CellPos) -> Option<DialogAnswer> {
        if self.buttons[0].is_some_and(|button| button.contains(at)) {
            return Some(self.accept());
        }
        if self.buttons[1].is_some_and(|button| button.contains(at)) {
            return Some(DialogAnswer::Cancel);
        }
        None
    }

    /// Draws the dialog centered inside `within`, clamped to `grid`.
    pub(crate) fn draw(
        &mut self,
        layer: &mut Layer,
        within: CellRect,
        grid: GridSize,
        palette: &Palette,
    ) {
        let text_cols = within.cols.saturating_sub(8).clamp(
            MIN_TEXT_COLS.min(grid.cols.saturating_sub(4)),
            MAX_TEXT_COLS,
        );
        if text_cols == 0 || grid.rows < 5 {
            self.buttons = [None, None];
            return;
        }
        let ok = " OK ";
        let cancel = " Cancel ";
        let buttons_cols = if self.cancelable {
            cells::text_width(ok) + cells::text_width(cancel) + 6
        } else {
            cells::text_width(ok) + 2
        };
        // Reserve space for borders, padding, buttons, and an optional prompt field.
        let other_rows = 6 + if self.field.is_some() { 2 } else { 0 };
        let max_lines = usize::from(grid.rows.saturating_sub(other_rows).max(1));
        // Request one extra line to detect whether the message overflowed.
        let mut lines = wrap(&self.message, usize::from(text_cols), max_lines + 1);
        if lines.len() > max_lines {
            lines.truncate(max_lines);
            if let Some(last) = lines.last_mut() {
                *last = cells::truncate(&format!("{last}…"), usize::from(text_cols));
            }
        }
        let widest = lines
            .iter()
            .map(|line| cells::text_width(line))
            .chain([buttons_cols])
            .chain(self.field.as_ref().map(|_| usize::from(text_cols)))
            .max()
            .unwrap_or(0);
        let inner = u16::try_from(widest).unwrap_or(text_cols).min(text_cols);
        let cols = inner + 4;
        let rows = u16::try_from(lines.len()).unwrap_or(1) + other_rows;
        let col = clamp_start(within.col, within.cols, cols, grid.cols);
        let row = clamp_start(within.row, within.rows, rows, grid.rows);
        let area = CellRect::new(CellPos::new(col, row), GridSize::new(cols, rows));
        draw_box(layer, area, palette);
        let mut y = row + 2;
        for line in &lines {
            layer.text(col + 2, y, inner, line, palette.panel);
            y += 1;
        }
        y += 1;
        if let Some(field) = self.field.as_mut() {
            let looks = Looks {
                text: palette.field,
                cursor: palette.cursor,
                selection: palette.cursor,
            };
            field.draw(layer, col + 2, y, inner, looks);
            y += 2;
        }
        // Align buttons to the right edge (OK, then Cancel). In very narrow terminals, buttons
        // that don't fit are left out; the keyboard still works.
        let end = col + 2 + inner;
        let mut x = end - u16::try_from(buttons_cols).unwrap_or(inner).min(inner);
        self.buttons = [None, None];
        let labels: &[(&str, usize)] = if self.cancelable {
            &[(ok, 0), (cancel, 1)]
        } else {
            &[(ok, 0)]
        };
        for &(label, index) in labels {
            let focused = (index == 1) == self.cancel_focused;
            let style = if focused {
                palette.highlight
            } else {
                palette.button
            };
            let width = u16::try_from(cells::text_width(label)).unwrap_or(0) + 2;
            if x + width > end {
                break;
            }
            layer.text(x, y, 1, "[", palette.panel);
            layer.text(x + 1, y, width - 2, label, style);
            layer.text(x + width - 1, y, 1, "]", palette.panel);
            self.buttons[index] = Some(CellRect::new(CellPos::new(x, y), GridSize::new(width, 1)));
            x += width + 2;
        }
    }
}

/// Centers a span of `len` cells within `start..start + span`, clamped to `0..screen`.
pub(crate) fn clamp_start(start: u16, span: u16, len: u16, screen: u16) -> u16 {
    let centered = start.saturating_add(span.saturating_sub(len) / 2);
    centered.min(screen.saturating_sub(len))
}

/// Draws a rounded border box filled with the panel background color.
pub(crate) fn draw_box(layer: &mut Layer, area: CellRect, palette: &Palette) {
    let (col, row, cols, rows) = (area.col, area.row, area.cols, area.rows);
    if cols < 2 || rows < 2 {
        return;
    }
    let border = palette.border;
    layer.text(col, row, 1, "╭", border);
    layer.fill(col + 1, row, cols - 2, '─', border);
    layer.text(col + cols - 1, row, 1, "╮", border);
    for y in row + 1..row + rows - 1 {
        layer.text(col, y, 1, "│", border);
        layer.fill(col + 1, y, cols - 2, ' ', palette.panel);
        layer.text(col + cols - 1, y, 1, "│", border);
    }
    let bottom = row + rows - 1;
    layer.text(col, bottom, 1, "╰", border);
    layer.fill(col + 1, bottom, cols - 2, '─', border);
    layer.text(col + cols - 1, bottom, 1, "╯", border);
}

/// Word-wraps `text` into at most `limit` lines of up to `cols` display cells each.
pub(crate) fn wrap(text: &str, cols: usize, limit: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut used = 0;
    let mut end_line = |line: &mut String, used: &mut usize| {
        lines.push(std::mem::take(line));
        *used = 0;
        lines.len() < limit
    };
    'paragraphs: for paragraph in text.lines() {
        for word in paragraph.split(' ') {
            let width = cells::text_width(word);
            let gap = usize::from(!line.is_empty());
            if used + gap + width > cols && !line.is_empty() && !end_line(&mut line, &mut used) {
                break 'paragraphs;
            }
            if used + width <= cols {
                if !line.is_empty() {
                    line.push(' ');
                    used += 1;
                }
                line.push_str(word);
                used += width;
                continue;
            }
            // Hard-break words that exceed the available line width.
            for cluster in cells::clusters(word) {
                let width = usize::from(cells::width(cluster));
                if used + width > cols && !line.is_empty() && !end_line(&mut line, &mut used) {
                    break 'paragraphs;
                }
                line.push_str(cluster);
                used += width;
            }
        }
        if !end_line(&mut line, &mut used) {
            break;
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

#[cfg(test)]
mod tests {
    use tgk_core::{Modifiers, Rgba8};

    use super::*;

    fn dialog(kind: DialogKind, message: &str) -> DialogBox {
        DialogBox::new(
            SurfaceId(1),
            Dialog {
                kind,
                message: message.to_owned(),
            },
        )
    }

    fn press(key: Key) -> KeyEvent {
        KeyEvent::press(key, Modifiers::NONE)
    }

    #[test]
    fn keys_answer_dialogs() {
        let answered = DialogKey::Answered;
        let mut alert = dialog(DialogKind::Alert, "Saved.");
        assert_eq!(alert.key(&press(Key::Tab)), DialogKey::Nothing);
        assert_eq!(alert.key(&press(Key::Char('n'))), DialogKey::Nothing);
        assert_eq!(
            alert.key(&press(Key::Enter)),
            answered(DialogAnswer::Accept(String::new()))
        );
        let mut confirm = dialog(DialogKind::Confirm, "Leave?");
        assert_eq!(confirm.key(&press(Key::Right)), DialogKey::Nothing);
        assert_eq!(
            confirm.key(&press(Key::Enter)),
            answered(DialogAnswer::Cancel)
        );
        let mut confirm = dialog(DialogKind::Confirm, "Leave?");
        assert_eq!(
            confirm.key(&press(Key::Char('y'))),
            answered(DialogAnswer::Accept(String::new()))
        );
        let mut prompt = dialog(
            DialogKind::Prompt {
                default: "Ada".to_owned(),
            },
            "Name?",
        );
        // The default value starts selected (matching browser prompt behavior); End keeps it.
        prompt.key(&press(Key::End));
        prompt.key(&press(Key::Backspace));
        prompt.paste("ndy");
        assert_eq!(
            prompt.key(&press(Key::Char('n'))),
            DialogKey::Nothing,
            "typed into the answer"
        );
        // Cmd+C / Ctrl+C copies selected text; Ctrl+C with no selection cancels.
        prompt.key(&KeyEvent::press(Key::Left, Modifiers::SHIFT));
        assert_eq!(
            prompt.key(&KeyEvent::press(Key::Char('c'), Modifiers::SUPER)),
            DialogKey::Copy("n".to_owned())
        );
        let ctrl_c = KeyEvent::press(Key::Char('c'), Modifiers::CTRL);
        assert_eq!(prompt.key(&ctrl_c), DialogKey::Copy("n".to_owned()));
        let mut alert = dialog(DialogKind::Alert, "Saved.");
        assert_eq!(alert.key(&ctrl_c), answered(DialogAnswer::Cancel));
        let mut empty = dialog(
            DialogKind::Prompt {
                default: String::new(),
            },
            "Name?",
        );
        assert_eq!(empty.key(&ctrl_c), answered(DialogAnswer::Cancel));
        assert_eq!(
            prompt.key(&press(Key::Enter)),
            answered(DialogAnswer::Accept("Adndyn".to_owned()))
        );
        assert_eq!(
            prompt.key(&press(Key::Escape)),
            answered(DialogAnswer::Cancel)
        );
    }

    #[test]
    fn narrow_dialogs_show_the_buttons_that_fit() {
        let palette = Palette::new(Rgba8::WHITE, Rgba8::BLACK);
        for cols in 1..30 {
            let grid = GridSize::new(cols, 12);
            let mut layer = Layer::new(grid);
            let mut confirm = dialog(DialogKind::Confirm, "Leave?");
            let screen = CellRect::new(CellPos::new(0, 0), grid);
            confirm.draw(&mut layer, screen, grid, &palette);
            let [ok, cancel] = confirm.buttons;
            assert_eq!(ok.is_some(), cols >= 10, "{cols} columns");
            assert_eq!(cancel.is_some(), cols >= 22, "{cols} columns");
            for button in [ok, cancel].into_iter().flatten() {
                assert!(button.col + button.cols <= cols - 2, "{cols} columns");
            }
        }
    }

    #[test]
    fn dialogs_are_drawn_centered_and_their_buttons_take_the_pointer() {
        let palette = Palette::new(Rgba8::WHITE, Rgba8::BLACK);
        let grid = GridSize::new(80, 24);
        let mut layer = Layer::new(grid);
        let mut confirm = dialog(
            DialogKind::Confirm,
            "Do you really want to leave this page?",
        );
        let screen = CellRect::new(CellPos::new(0, 0), GridSize::new(80, 23));
        confirm.draw(&mut layer, screen, grid, &palette);
        let corner = |col, row| layer.cell(col, row).map(|cell| cell.ch);
        assert_eq!((corner(19, 8), corner(60, 14)), (Some('╭'), Some('╯')));
        let ok = confirm.buttons[0].unwrap();
        let cancel = confirm.buttons[1].unwrap();
        assert_eq!(
            confirm.press(CellPos::new(cancel.col + 2, cancel.row)),
            Some(DialogAnswer::Cancel)
        );
        assert_eq!(
            confirm.press(CellPos::new(ok.col, ok.row)),
            Some(DialogAnswer::Accept(String::new()))
        );
        assert_eq!(confirm.press(CellPos::new(20, 9)), None);
        let row: String = (ok.col..cancel.col + cancel.cols)
            .map(|col| layer.cell(col, ok.row).map_or('?', |cell| cell.ch))
            .collect();
        assert_eq!(row, "[ OK ]  [ Cancel ]");
        assert_eq!(
            layer.cell(ok.col + 1, ok.row).map(|cell| cell.style),
            Some(palette.highlight)
        );
    }

    #[test]
    fn messages_wrap_between_words() {
        let all = usize::MAX;
        assert_eq!(
            wrap("one two three four", 9, all),
            ["one two", "three", "four"]
        );
        assert_eq!(wrap("abcdefghij", 4, all), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap("a\n\nb", 4, all), ["a", "", "b"]);
        assert_eq!(wrap("", 4, all), [""]);
        // Stops after `limit` lines even for very large inputs.
        assert_eq!(wrap("one two three four", 9, 2), ["one two", "three"]);
        assert_eq!(wrap(&"x".repeat(1 << 20), 4, 2), ["xxxx", "xxxx"]);
        // A wide character on a 1-cell line still gets its own line.
        assert_eq!(wrap("日本", 1, all), ["日", "本"]);
        // Long words break between emoji, never inside one.
        assert_eq!(wrap("👍🏽👍🏽", 3, all), ["👍🏽", "👍🏽"]);
        assert_eq!(clamp_start(0, 80, 42, 80), 19);
        assert_eq!(clamp_start(70, 4, 20, 80), 60);
    }
}
