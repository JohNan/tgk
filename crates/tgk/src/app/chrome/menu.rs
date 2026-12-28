//! Popup menus (such as HTML `<select>` dropdowns) rendered as scrollable text-cell boxes.

use std::ops::Range;

use tgk_core::{
    CellPos, CellRect, Choice, GridSize, Key, KeyEvent, KeyKind, KeypadKey, Menu, MenuItem,
    Modifiers,
};

use super::cells::{self, Layer};
use super::dialog::draw_box;
use super::{Palette, Pointer};
use crate::app::surface::SurfaceId;

/// Maximum number of visible menu rows before scrolling kicks in.
const MAX_ROWS: u16 = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Line {
    Heading(String),
    Choice { choice: Choice, grouped: bool },
    Separator,
}

impl Line {
    /// Returns the choice ID if this line is an enabled, selectable choice.
    fn choice(&self) -> Option<u32> {
        match self {
            Self::Choice { choice, .. } if choice.enabled => Some(choice.id),
            _ => None,
        }
    }

    fn label(&self) -> &str {
        match self {
            Self::Heading(label) => label,
            Self::Choice { choice, .. } => &choice.label,
            Self::Separator => "",
        }
    }

    /// Inner width in cells: 1-cell side padding plus checkmark/indent for choices.
    fn cols(&self) -> usize {
        let before = match self {
            Self::Choice { grouped, .. } => 3 + if *grouped { 2 } else { 0 },
            Self::Heading(_) | Self::Separator => 1,
        };
        before + cells::text_width(self.label()) + 1
    }
}

/// Result of handling an input event on a popup menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The menu remains open.
    Open,
    /// The menu closed, optionally with the chosen item's ID.
    Closed(Option<u32>),
}

/// An active popup menu overlay.
#[derive(Debug)]
pub(crate) struct MenuBox {
    /// Surface that opened this menu.
    pub(crate) owner: SurfaceId,
    lines: Vec<Line>,
    /// Index of the currently highlighted choice line.
    highlighted: Option<usize>,
    /// Index of the first visible line in the scroll window.
    scroll: usize,
    /// Cell directly below the anchor element.
    anchor: CellPos,
    /// Minimum inner width in cells.
    min_cols: u16,
    /// Width in cells of the widest line.
    widest: usize,
    /// Last rendered outer box rectangle.
    area: Option<CellRect>,
    /// Set once the pointer hovers a choice, enabling click-drag-release selection.
    hovered: bool,
}

impl MenuBox {
    /// Creates a popup menu anchored at `anchor` with at least `min_cols` width.
    pub(crate) fn new(owner: SurfaceId, menu: &Menu, anchor: CellPos, min_cols: u16) -> Self {
        let line = |choice: &Choice, grouped| Line::Choice {
            choice: choice.clone(),
            grouped,
        };
        let mut lines = Vec::new();
        for item in &menu.items {
            match item {
                MenuItem::Choice(choice) => lines.push(line(choice, false)),
                MenuItem::Group { label, choices } => {
                    lines.push(Line::Heading(label.clone()));
                    lines.extend(choices.iter().map(|choice| line(choice, true)));
                }
                MenuItem::Separator => lines.push(Line::Separator),
                _ => {}
            }
        }
        let highlighted = lines
            .iter()
            .position(|line| {
                matches!(line, Line::Choice { choice, .. } if choice.selected && choice.enabled)
            })
            .or_else(|| lines.iter().position(|line| line.choice().is_some()));
        let widest = lines.iter().map(Line::cols).max().unwrap_or(4);
        Self {
            owner,
            lines,
            highlighted,
            scroll: 0,
            anchor,
            min_cols,
            widest,
            area: None,
            hovered: false,
        }
    }

    /// Returns `(highlighted, scroll)` for dirty-checking whether the menu needs a redraw.
    pub(crate) fn view(&self) -> (Option<usize>, usize) {
        (self.highlighted, self.scroll)
    }

    fn choice_at(&self, line: usize) -> Option<u32> {
        self.lines.get(line).and_then(Line::choice)
    }

    /// Advances up to `steps` enabled choices from `from` in the given direction.
    fn step(&self, from: Option<usize>, forward: bool, steps: usize) -> Option<usize> {
        let selectable = |&line: &usize| self.choice_at(line).is_some();
        let mut at = from;
        for _ in 0..steps {
            let next = if forward {
                (at.map_or(0, |line| line + 1)..self.lines.len()).find(selectable)
            } else {
                (0..at.unwrap_or(self.lines.len())).rfind(selectable)
            };
            let Some(next) = next else {
                break;
            };
            at = Some(next);
        }
        at
    }

    /// Handles navigation keys, type-ahead jump, Enter/Space selection, and Escape/Ctrl+C cancel.
    pub(crate) fn key(&mut self, key: &KeyEvent) -> Outcome {
        if key.kind == KeyKind::Release {
            return Outcome::Open;
        }
        let page = usize::from(self.visible_rows().max(1));
        let modifiers = key.modifiers.without_locks();
        let (from, forward, steps) = match key.key {
            Key::Up | Key::Keypad(KeypadKey::Up) => (self.highlighted, false, 1),
            Key::Down | Key::Keypad(KeypadKey::Down) => (self.highlighted, true, 1),
            Key::PageUp | Key::Keypad(KeypadKey::PageUp) => (self.highlighted, false, page),
            Key::PageDown | Key::Keypad(KeypadKey::PageDown) => (self.highlighted, true, page),
            Key::Home | Key::Keypad(KeypadKey::Home) => (None, true, 1),
            Key::End | Key::Keypad(KeypadKey::End) => (None, false, 1),
            Key::Enter | Key::Keypad(KeypadKey::Enter) | Key::Char(' ') | Key::Tab => {
                return Outcome::Closed(self.highlighted.and_then(|line| self.choice_at(line)));
            }
            Key::Escape => return Outcome::Closed(None),
            Key::Char('c') if modifiers == Modifiers::CTRL => return Outcome::Closed(None),
            Key::Char(c) if modifiers == Modifiers::NONE || modifiers == Modifiers::SHIFT => {
                self.type_ahead(c);
                self.keep_highlight_in_view();
                return Outcome::Open;
            }
            _ => return Outcome::Open,
        };
        self.highlighted = self.step(from, forward, steps);
        self.keep_highlight_in_view();
        Outcome::Open
    }

    /// Jumps to the next enabled choice whose label starts with `c` (case-insensitive).
    fn type_ahead(&mut self, c: char) {
        let start = self.highlighted.map_or(0, |line| line + 1);
        let count = self.lines.len();
        let starts_with = |line: &Line| {
            line.label()
                .chars()
                .next()
                .is_some_and(|first| first.to_lowercase().eq(c.to_lowercase()))
        };
        if let Some(found) = (0..count)
            .map(|offset| (start + offset) % count)
            .find(|&line| self.choice_at(line).is_some() && starts_with(&self.lines[line]))
        {
            self.highlighted = Some(found);
        }
    }

    /// Handles pointer movement, clicks, and drag-releases on or outside the menu.
    pub(crate) fn pointer(&mut self, at: CellPos, action: Pointer) -> Outcome {
        let (press, release) = (action == Pointer::Press, action == Pointer::Release);
        if !self.covers(at) {
            return if press {
                Outcome::Closed(None)
            } else {
                Outcome::Open
            };
        }
        let Some(line) = self.line_at(at.row) else {
            return Outcome::Open;
        };
        if let Some(id) = self.choice_at(line) {
            if press || (release && self.hovered) {
                return Outcome::Closed(Some(id));
            }
            if !release {
                self.highlighted = Some(line);
                self.hovered = true;
            }
        }
        Outcome::Open
    }

    /// Scrolls the menu viewport by `lines` (positive scrolls down).
    pub(crate) fn scroll(&mut self, lines: i32) {
        let max = self
            .lines
            .len()
            .saturating_sub(usize::from(self.visible_rows()));
        let scroll = i64::try_from(self.scroll).unwrap_or(i64::MAX) + i64::from(lines);
        self.scroll = usize::try_from(scroll.max(0)).unwrap_or(0).min(max);
    }

    /// Returns `true` if `at` falls inside the rendered menu box.
    pub(crate) fn covers(&self, at: CellPos) -> bool {
        self.area.is_some_and(|area| area.contains(at))
    }

    /// Maps a screen row to its line index, if it falls inside the visible content rows.
    fn line_at(&self, row: u16) -> Option<usize> {
        let area = self.area?;
        let first = area.row + 1;
        (row >= first && row < area.row + area.rows - 1)
            .then(|| self.scroll + usize::from(row - first))
            .filter(|&line| line < self.lines.len())
    }

    fn visible_rows(&self) -> u16 {
        self.area
            .map_or(MAX_ROWS, |area| area.rows.saturating_sub(2))
    }

    fn keep_highlight_in_view(&mut self) {
        let Some(line) = self.highlighted else {
            return;
        };
        let rows = usize::from(self.visible_rows().max(1));
        if line < self.scroll {
            self.scroll = line;
        } else if line >= self.scroll + rows {
            self.scroll = line + 1 - rows;
        }
    }

    /// Draws the menu within `rows`, opening below the anchor when space allows or above otherwise.
    pub(crate) fn draw(
        &mut self,
        layer: &mut Layer,
        grid: GridSize,
        rows: Range<u16>,
        palette: &Palette,
    ) {
        let cols = u16::try_from(self.widest)
            .unwrap_or(u16::MAX)
            .max(self.min_cols)
            .saturating_add(2)
            .min(grid.cols);
        let wanted = u16::try_from(self.lines.len())
            .unwrap_or(u16::MAX)
            .min(MAX_ROWS)
            + 2;
        let anchor = self.anchor.row.max(rows.start);
        let below = rows.end.saturating_sub(anchor);
        // `anchor.row` is below the triggering element, so opening upward leaves 1 row for it.
        let above = anchor.saturating_sub(1).saturating_sub(rows.start);
        let (row, rows) = if wanted <= below || below >= above {
            (anchor, wanted.min(below))
        } else {
            let shown = wanted.min(above);
            (anchor - 1 - shown, shown)
        };
        if rows < 3 || cols < 6 {
            self.area = None;
            return;
        }
        let col = self.anchor.col.min(grid.cols - cols);
        let area = CellRect::new(CellPos::new(col, row), GridSize::new(cols, rows));
        // Only bring the highlight back into view when the menu moves or resizes, so the wheel
        // can scroll it out of view.
        if self.area.replace(area) != Some(area) {
            self.keep_highlight_in_view();
        }
        let shown = usize::from(rows - 2);
        self.scroll = self.scroll.min(self.lines.len().saturating_sub(shown));
        draw_box(layer, area, palette);
        let inner = cols - 2;
        for (offset, line) in self.lines.iter().enumerate().skip(self.scroll).take(shown) {
            let y = row + 1 + u16::try_from(offset - self.scroll).unwrap_or(0);
            let highlighted = self.highlighted == Some(offset);
            let style = match line {
                _ if highlighted => palette.highlight,
                Line::Choice { choice, .. } if !choice.enabled => palette.muted,
                Line::Heading(_) => palette.muted,
                _ => palette.panel,
            };
            layer.fill(col + 1, y, inner, ' ', style);
            match line {
                Line::Separator => layer.fill(col + 1, y, inner, '─', palette.border),
                Line::Heading(label) => {
                    layer.text(col + 2, y, inner - 2, label, palette.muted.bold());
                }
                Line::Choice { choice, grouped } => {
                    let mark = if choice.selected { "✓" } else { " " };
                    layer.text(col + 2, y, 1, mark, style);
                    let indent = if *grouped { 2 } else { 0 };
                    let text = cells::truncate(
                        &choice.label,
                        usize::from(inner.saturating_sub(4 + indent)),
                    );
                    layer.text(
                        col + 4 + indent,
                        y,
                        inner.saturating_sub(4 + indent),
                        &text,
                        style,
                    );
                }
            }
        }
        // Draw scroll indicators on the top/bottom borders when more items exist off-screen.
        if self.scroll > 0 {
            layer.text(col + cols - 2, row, 1, "▲", palette.border);
        }
        if self.scroll + shown < self.lines.len() {
            layer.text(col + cols - 2, row + rows - 1, 1, "▼", palette.border);
        }
    }
}

#[cfg(test)]
mod tests {
    use tgk_core::{Choice, PixelPoint, Rgba8};

    use super::*;

    fn choice(id: u32, label: &str) -> Choice {
        Choice {
            id,
            label: label.to_owned(),
            selected: id == 3,
            enabled: id != 2,
        }
    }

    fn menu() -> MenuBox {
        let menu = Menu {
            position: PixelPoint::ORIGIN,
            min_width: 0,
            items: vec![
                MenuItem::Choice(choice(1, "Apple")),
                MenuItem::Choice(choice(2, "Banana")),
                MenuItem::Separator,
                MenuItem::Group {
                    label: "Citrus".to_owned(),
                    choices: vec![choice(3, "Lemon"), choice(4, "Lime")],
                },
            ],
        };
        MenuBox::new(SurfaceId(1), &menu, CellPos::new(4, 2), 10)
    }

    fn press(key: Key) -> KeyEvent {
        KeyEvent::press(key, Modifiers::NONE)
    }

    #[test]
    fn keys_move_over_enabled_choices_and_choose() {
        let mut menu = menu();
        // Lemon starts selected.
        assert_eq!(menu.highlighted, Some(4));
        assert_eq!(menu.key(&press(Key::Up)), Outcome::Open);
        // Skips the heading, separator, and disabled Banana.
        assert_eq!(menu.highlighted, Some(0));
        menu.key(&press(Key::Up));
        assert_eq!(menu.highlighted, Some(0), "stays at the first item");
        menu.key(&press(Key::End));
        assert_eq!(menu.key(&press(Key::Enter)), Outcome::Closed(Some(4)));
        menu.key(&press(Key::Char('l')));
        assert_eq!(menu.highlighted, Some(4), "wraps from Lime back to Lemon");
        menu.key(&press(Key::Char('L')));
        assert_eq!(menu.highlighted, Some(5));
        assert_eq!(menu.key(&press(Key::Escape)), Outcome::Closed(None));
    }

    #[test]
    fn menus_are_drawn_below_their_element_and_take_the_pointer() {
        let palette = Palette::new(Rgba8::WHITE, Rgba8::BLACK);
        let grid = GridSize::new(40, 20);
        let mut layer = Layer::new(grid);
        let mut menu = menu();
        menu.draw(&mut layer, grid, 0..grid.rows - 1, &palette);
        let area = menu.area.unwrap();
        // Lemon is the widest row (checkmark + group indent + borders).
        assert_eq!((area.col, area.row, area.cols, area.rows), (4, 2, 13, 8));
        let line = |row: u16| -> String {
            (area.col..area.col + area.cols)
                .map(|col| layer.cell(col, row).map_or('?', |cell| cell.ch))
                .collect()
        };
        assert_eq!(line(2), "╭───────────╮");
        assert_eq!(line(3), "│   Apple   │");
        assert_eq!(line(5), "│───────────│");
        assert_eq!(line(6), "│ Citrus    │");
        assert_eq!(line(7), "│ ✓   Lemon │");
        // Hovering highlights a choice; releasing over a hovered choice selects it.
        assert_eq!(
            menu.pointer(CellPos::new(6, 3), Pointer::Move),
            Outcome::Open
        );
        assert_eq!(menu.highlighted, Some(0));
        assert_eq!(
            menu.pointer(CellPos::new(6, 4), Pointer::Release),
            Outcome::Open,
            "Banana is disabled"
        );
        assert_eq!(
            menu.pointer(CellPos::new(6, 3), Pointer::Release),
            Outcome::Closed(Some(1))
        );
        // Clicking outside closes the menu without selecting anything.
        assert_eq!(
            menu.pointer(CellPos::new(30, 3), Pointer::Press),
            Outcome::Closed(None)
        );
        assert!(menu.covers(CellPos::new(4, 2)) && !menu.covers(CellPos::new(3, 2)));
    }

    #[test]
    fn long_menus_scroll_and_open_upwards_near_the_bottom() {
        let items: Vec<MenuItem> = (1..=40)
            .map(|id| MenuItem::Choice(choice(id + 10, &format!("Item {id}"))))
            .collect();
        let menu_spec = Menu {
            position: PixelPoint::ORIGIN,
            min_width: 0,
            items,
        };
        let palette = Palette::new(Rgba8::WHITE, Rgba8::BLACK);
        let grid = GridSize::new(40, 30);
        let mut layer = Layer::new(grid);
        let mut menu = MenuBox::new(SurfaceId(1), &menu_spec, CellPos::new(0, 25), 0);
        menu.draw(&mut layer, grid, 0..grid.rows - 1, &palette);
        let area = menu.area.unwrap();
        // Only 4 rows fit below the anchor vs. 24 above, so it opens upward capped at 16 items.
        assert_eq!((area.row, area.rows), (6, 18));
        menu.key(&press(Key::End));
        menu.draw(&mut layer, grid, 0..grid.rows - 1, &palette);
        assert_eq!(menu.scroll, 24);
        menu.scroll(-30);
        menu.draw(&mut layer, grid, 0..grid.rows - 1, &palette);
        assert_eq!(menu.scroll, 0, "the highlight may scroll out of view");
        menu.scroll(100);
        assert_eq!(menu.scroll, 24);
        // A key press brings the highlight back, and so does resizing or moving the menu.
        menu.key(&press(Key::Home));
        assert_eq!(menu.scroll, 0);
        menu.scroll(100);
        let smaller = GridSize::new(8, 30);
        menu.draw(
            &mut Layer::new(smaller),
            smaller,
            0..smaller.rows - 1,
            &palette,
        );
        assert_eq!(menu.scroll, 0);
    }
}
