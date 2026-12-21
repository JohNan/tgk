//! Terminal UI chrome drawn around and over graphics surfaces: the application's text layer, the
//! status row (status text, notices, link targets, tooltips, and HUD), line-editing prompts, the
//! top toolbar and floating status bubbles, modal dialogs, and popup menus.
//!
//! Chrome widgets compose on top of the application's [`TextLayer`] in a cell [`Layer`] whenever
//! state changes, and only changed cells are written to the terminal. Dialogs, menus, and bubbles
//! use explicit background colors so they cover underlying graphics surfaces; the toolbar
//! rasterizes its buttons and address pill as an image placed behind row 0's text cells.

mod cells;
mod dialog;
mod editor;
mod menu;
mod paint;
mod toolbar;

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use tgk_core::{
    CellPos, CellRect, CellSize, Dialog, DialogAnswer, FrameBuffer, GridSize, Key, KeyEvent,
    KeyKind, Menu, PointerShape, Rgba8,
};
use tgk_protocol::placeholder;
use tgk_term::MouseEvent;

use self::cells::Layer;
pub use self::cells::{TextLayer, TextStyle};
use self::dialog::{DialogBox, DialogKey};
use self::editor::{Edit, LineEditor, Looks};
use self::menu::{MenuBox, Outcome};
pub(crate) use self::toolbar::Spot;
use self::toolbar::ToolbarState;
pub use self::toolbar::{Toolbar, ToolbarAction};
use super::surface::SurfaceId;

/// How long a transient notice stays visible before automatically clearing.
pub(crate) const NOTICE_TIME: Duration = Duration::from_secs(4);

/// Chrome color palette derived from the terminal's foreground and background colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Palette {
    pub(crate) panel: TextStyle,
    pub(crate) border: TextStyle,
    pub(crate) muted: TextStyle,
    pub(crate) highlight: TextStyle,
    pub(crate) button: TextStyle,
    pub(crate) field: TextStyle,
    pub(crate) cursor: TextStyle,
    status: TextStyle,
    hint: TextStyle,
    hud: TextStyle,
    bubble: TextStyle,
    pub(crate) toolbar: ToolbarColors,
}

/// Colors used for the toolbar's pixel background, icons, and address text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ToolbarColors {
    pub(crate) background: Rgba8,
    pub(crate) field: Rgba8,
    pub(crate) field_hover: Rgba8,
    pub(crate) ring: Rgba8,
    pub(crate) caret: Rgba8,
    pub(crate) selection: Rgba8,
    pub(crate) icon: Rgba8,
    pub(crate) icon_hover: Rgba8,
    pub(crate) icon_disabled: Rgba8,
    pub(crate) hover: Rgba8,
    pub(crate) pressed: Rgba8,
    pub(crate) text: TextStyle,
    pub(crate) muted: TextStyle,
    pub(crate) title: TextStyle,
}

impl Palette {
    /// Derives a harmonious chrome palette from the terminal's `fg` and `bg` colors.
    pub(crate) fn new(fg: Rgba8, bg: Rgba8) -> Self {
        let mix = |amount: u16| {
            let channel = |from: u8, to: u8| {
                let mixed = (u16::from(from) * (100 - amount) + u16::from(to) * amount + 50) / 100;
                u8::try_from(mixed).unwrap_or(u8::MAX)
            };
            Rgba8::opaque(
                channel(bg.r, fg.r),
                channel(bg.g, fg.g),
                channel(bg.b, fg.b),
            )
        };
        let panel = mix(12);
        Self {
            panel: TextStyle::colors(fg, panel),
            border: TextStyle::colors(mix(45), panel),
            muted: TextStyle::colors(mix(55), panel),
            highlight: TextStyle::colors(bg, mix(85)),
            button: TextStyle::colors(fg, mix(25)),
            field: TextStyle::colors(fg, mix(22)),
            cursor: TextStyle::colors(mix(22), fg),
            status: TextStyle::new(),
            hint: TextStyle::new().fg(mix(60)),
            hud: TextStyle::new().reverse(),
            bubble: TextStyle::colors(fg, mix(16)),
            toolbar: ToolbarColors {
                background: bg,
                field: mix(10),
                field_hover: mix(14),
                ring: mix(45),
                caret: fg,
                selection: mix(36),
                icon: mix(75),
                icon_hover: fg,
                icon_disabled: mix(28),
                hover: mix(12),
                pressed: mix(20),
                text: TextStyle::new(),
                muted: TextStyle::new().fg(mix(55)),
                title: TextStyle::new().fg(mix(45)),
            },
        }
    }
}

/// Result of routing an input event through the chrome layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Answer {
    /// Consumed by chrome with no further action needed.
    Nothing,
    /// Unhandled key while the address bar has focus; forward to application shortcuts only.
    Passed,
    /// The status-row prompt closed (`Some` on submit, `None` on cancel).
    Prompt(Option<String>),
    /// The user answered a modal dialog belonging to a surface.
    Dialog(SurfaceId, DialogAnswer),
    /// A popup menu closed (`Some(id)` if a choice was picked, `None` if dismissed).
    Menu(SurfaceId, Option<u32>),
    /// The user triggered a toolbar action.
    Toolbar(ToolbarAction),
    /// Text copied or cut from an input field, ready to write to the clipboard.
    Copy(String),
}

/// Simplified pointer action forwarded to modal chrome widgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pointer {
    Press,
    Release,
    Move,
    /// Wheel scroll steps (positive scrolls down).
    Scroll(i32),
}

/// Active single-line prompt displayed in the status row.
#[derive(Debug)]
struct Prompt {
    label: String,
    editor: LineEditor,
}

/// Manages all UI chrome overlays and diffs their cell output onto the terminal.
#[derive(Debug)]
pub(crate) struct Chrome {
    shown: Layer,
    next: Layer,
    /// Application text layer composited beneath chrome widgets.
    text: TextLayer,
    /// Set when chrome state changes and `next` needs recomposition.
    stale: bool,
    palette: Palette,
    /// Bottom status row index when reserved by a fullscreen surface.
    status_row: Option<u16>,
    status: String,
    notice: Option<(String, Instant)>,
    link: Option<String>,
    tooltip: Option<String>,
    hud: Option<String>,
    prompt: Option<Prompt>,
    /// FIFO queue of pending modal dialogs (front is visible).
    dialogs: VecDeque<DialogBox>,
    menu: Option<MenuBox>,
    toolbar: Option<ToolbarState>,
    /// True once the alternate screen is active and the toolbar can be displayed.
    toolbar_shown: bool,
    /// True in Unicode placeholder mode, where address cells must draw their own background fill
    /// because the toolbar image cannot render behind text cells.
    toolbar_text: bool,
    /// Current pointer cell, used to move floating hint bubbles out of the cursor's way.
    pointer: Option<CellPos>,
    /// Placeholder regions underneath the chrome that must be restored when chrome clears.
    beneath: Vec<(CellRect, placeholder::Writer)>,
}

impl Chrome {
    /// Creates a chrome manager for `grid` using `palette`. Set `toolbar_text` to `true` when
    /// running in Unicode placeholder mode.
    pub(crate) fn new(grid: GridSize, palette: Palette, toolbar_text: bool) -> Self {
        Self {
            shown: Layer::new(grid),
            next: Layer::new(grid),
            text: TextLayer::new(grid),
            stale: true,
            palette,
            status_row: None,
            status: String::new(),
            notice: None,
            link: None,
            tooltip: None,
            hud: None,
            prompt: None,
            dialogs: VecDeque::new(),
            menu: None,
            toolbar: None,
            toolbar_shown: false,
            toolbar_text,
            pointer: None,
            beneath: Vec::new(),
        }
    }

    /// Registers underlying Unicode placeholder regions to restore when chrome overlays clear.
    pub(crate) fn set_beneath(&mut self, beneath: Vec<(CellRect, placeholder::Writer)>) {
        self.beneath = beneath;
    }

    /// Resizes the chrome layers, dismissing any open popup menu (whose anchor is now stale).
    pub(crate) fn resize(&mut self, grid: GridSize) -> Option<Answer> {
        self.shown.resize(grid);
        self.next = Layer::new(grid);
        self.text.resize(grid);
        self.stale = true;
        self.menu.take().map(|menu| Answer::Menu(menu.owner, None))
    }

    /// Assumes none of the chrome's cells are on screen, so the next write redraws only the
    /// chrome's own cells and leaves every other cell untouched.
    pub(crate) fn invalidate(&mut self) {
        self.shown.clear();
        self.stale = true;
    }

    /// Like [`Chrome::invalidate`], but only for the cells in `rect` (typically right after
    /// placeholder rows were written over `rect`). Cells outside `rect` keep whatever the chrome
    /// knew about them before.
    pub(crate) fn invalidate_rect(&mut self, rect: CellRect) {
        self.shown.erase(rect);
        self.stale = true;
    }

    /// Forgets what is currently on screen so the next write rewrites every cell, clearing any
    /// cells the chrome leaves empty.
    ///
    /// Used on the alternate screen after a resize or after the shell may have written over it.
    /// During a resize, iTerm2 rewraps rows, and both iTerm2 and libghostty-based terminals drop
    /// rows from the top when the bottom row holds text.
    pub(crate) fn forget_screen(&mut self) {
        self.shown.forget();
        self.stale = true;
    }

    /// Configures or removes the top toolbar.
    pub(crate) fn set_toolbar(&mut self, toolbar: Option<&Toolbar>) {
        match (&mut self.toolbar, toolbar) {
            (Some(state), Some(toolbar)) => self.stale |= state.set(toolbar),
            (None, None) => {}
            (state, toolbar) => {
                *state = toolbar.cloned().map(ToolbarState::new);
                self.stale = true;
            }
        }
    }

    /// Number of rows reserved at the top of the alternate screen by the toolbar (`0` or `1`).
    pub(crate) fn toolbar_rows(&self) -> u16 {
        u16::from(self.toolbar.is_some())
    }

    /// Toggles whether the toolbar is currently visible (only on the alternate screen).
    pub(crate) fn set_toolbar_shown(&mut self, shown: bool) {
        if self.toolbar_shown == shown {
            return;
        }
        self.toolbar_shown = shown;
        self.stale = true;
        if let Some(toolbar) = self.toolbar.as_mut().filter(|_| !shown) {
            toolbar.blur();
        }
    }

    fn shown_toolbar(&mut self) -> Option<&mut ToolbarState> {
        self.toolbar.as_mut().filter(|_| self.toolbar_shown)
    }

    /// Focuses and selects all text in the toolbar's address bar. Returns `false` if no toolbar
    /// is visible.
    pub(crate) fn focus_address(&mut self) -> bool {
        let Some(toolbar) = self.shown_toolbar() else {
            return false;
        };
        toolbar.focus();
        self.stale = true;
        true
    }

    /// Returns `true` if the toolbar address field currently holds keyboard focus.
    pub(crate) fn has_keyboard(&self) -> bool {
        self.toolbar.as_ref().is_some_and(ToolbarState::has_focus)
    }

    /// Routes a mouse event to the visible toolbar, returning `None` if it belongs below.
    pub(crate) fn toolbar_mouse(
        &mut self,
        mouse: &MouseEvent,
        spot: Spot,
        ratio: f32,
        now: Instant,
    ) -> Option<Answer> {
        let cols = self.next.size().cols;
        let toolbar = self.shown_toolbar()?;
        let answer = toolbar.mouse(mouse, spot, cols, ratio, now);
        self.stale |= toolbar.take_redraw();
        answer
    }

    /// Drops any captured toolbar pointer press when focus or pointer capture moves elsewhere.
    pub(crate) fn release_pointer(&mut self) {
        if let Some(toolbar) = self.toolbar.as_mut() {
            toolbar.release();
            self.stale |= toolbar.take_redraw();
        }
    }

    /// Releases toolbar capture and hover state when a modal dialog or menu opens.
    fn take_pointer(&mut self) {
        self.release_pointer();
        self.toolbar_pointer_left();
    }

    /// Clears toolbar hover state when the pointer moves away.
    pub(crate) fn toolbar_pointer_left(&mut self) {
        if let Some(toolbar) = self.toolbar.as_mut() {
            toolbar.pointer_left();
            self.stale |= toolbar.take_redraw();
        }
    }

    /// Returns the cursor shape for `cell` if it lies on the toolbar (or while dragging in it).
    pub(crate) fn toolbar_pointer_shape(&self, cell: Option<CellPos>) -> Option<PointerShape> {
        let cols = self.next.size().cols;
        let toolbar = self.toolbar.as_ref().filter(|_| self.toolbar_shown)?;
        toolbar.pointer_shape(cell, cols)
    }

    /// Rasterizes the toolbar bitmap if its visual state changed since the last paint.
    pub(crate) fn paint_toolbar(&mut self, cell: CellSize) -> Option<FrameBuffer> {
        let cols = self.next.size().cols;
        let palette = self.palette;
        self.toolbar.as_mut()?.paint(cols, cell, &palette)
    }

    /// Forces the toolbar bitmap to repaint on the next frame (e.g., after screen reset).
    pub(crate) fn repaint_toolbar(&mut self) {
        if let Some(toolbar) = self.toolbar.as_mut() {
            toolbar.repaint();
        }
    }

    /// Updates the pointer cell so floating link/tooltip bubbles dodge the cursor.
    pub(crate) fn set_pointer(&mut self, at: Option<CellPos>) {
        if self.pointer == at {
            return;
        }
        let hint = self.hint();
        let place = hint.as_deref().map(|hint| self.hint_place(hint));
        self.pointer = at;
        self.stale |= hint.as_deref().map(|hint| self.hint_place(hint)) != place;
    }

    /// Sets or clears the row index reserved for the bottom status bar.
    pub(crate) fn set_status_row(&mut self, row: Option<u16>) {
        if self.status_row != row {
            self.status_row = row;
            self.stale = true;
        }
    }

    pub(crate) fn set_status(&mut self, text: &str) {
        if self.status != text {
            text.clone_into(&mut self.status);
            self.stale = true;
        }
    }

    /// Displays a transient notice for [`NOTICE_TIME`].
    pub(crate) fn notice(&mut self, text: &str, now: Instant) {
        self.notice = Some((text.to_owned(), now + NOTICE_TIME));
        self.stale = true;
    }

    pub(crate) fn set_link(&mut self, link: Option<String>) {
        if self.link != link {
            self.link = link;
            self.stale = true;
        }
    }

    pub(crate) fn set_tooltip(&mut self, tooltip: Option<String>) {
        if self.tooltip != tooltip {
            self.tooltip = tooltip;
            self.stale = true;
        }
    }

    /// Sets or clears the HUD text overlay.
    pub(crate) fn set_hud(&mut self, line: Option<String>) {
        if self.hud != line {
            self.hud = line;
            self.stale = true;
        }
    }

    #[cfg(test)]
    pub(crate) fn hud_shown(&self) -> bool {
        self.hud.is_some()
    }

    /// Opens an inline prompt in the status row with `label` and pre-selected `text`.
    pub(crate) fn open_prompt(&mut self, label: &str, text: &str) {
        self.prompt = Some(Prompt {
            label: label.to_owned(),
            editor: LineEditor::new(text),
        });
        self.stale = true;
    }

    #[cfg(test)]
    pub(crate) fn prompt_open(&self) -> bool {
        self.prompt.is_some()
    }

    /// Enqueues a modal dialog requested by `owner` and releases any toolbar pointer capture.
    pub(crate) fn open_dialog(&mut self, owner: SurfaceId, dialog: Dialog) {
        self.take_pointer();
        self.dialogs.push_back(DialogBox::new(owner, dialog));
        self.stale = true;
    }

    /// Opens a popup menu anchored at `anchor`, dismissing any previously open menu.
    pub(crate) fn open_menu(
        &mut self,
        owner: SurfaceId,
        menu: &Menu,
        anchor: CellPos,
        min_cols: u16,
    ) -> Option<Answer> {
        self.take_pointer();
        self.stale = true;
        self.menu
            .replace(MenuBox::new(owner, menu, anchor, min_cols))
            .map(|old| Answer::Menu(old.owner, None))
    }

    /// Drops any pending dialogs or open menu belonging to a removed surface.
    pub(crate) fn forget(&mut self, owner: SurfaceId) {
        let before = self.dialogs.len();
        self.dialogs.retain(|dialog| dialog.owner != owner);
        if self.menu.as_ref().is_some_and(|menu| menu.owner == owner) {
            self.menu = None;
            self.stale = true;
        }
        self.stale |= self.dialogs.len() != before;
    }

    /// Returns `true` when a modal dialog or popup menu is capturing keyboard and pointer input.
    pub(crate) fn is_modal(&self) -> bool {
        !self.dialogs.is_empty() || self.menu.is_some()
    }

    /// Routes a key event to the front-most active chrome widget (dialog, menu, toolbar address
    /// bar, or status prompt), or returns `None` if no chrome widget holds keyboard focus.
    pub(crate) fn key(&mut self, key: &KeyEvent) -> Option<Answer> {
        if !self.is_modal() && self.prompt.is_none() && !self.has_keyboard() {
            return None;
        }
        if key.kind == KeyKind::Release || matches!(key.key, Key::Modifier(_)) {
            return Some(Answer::Nothing);
        }
        if let Some(dialog) = self.dialogs.front_mut() {
            self.stale = true;
            return Some(match dialog.key(key) {
                DialogKey::Answered(answer) => self.close_dialog(answer),
                DialogKey::Copy(text) => Answer::Copy(text),
                DialogKey::Nothing => Answer::Nothing,
            });
        }
        if let Some(menu) = self.menu.as_mut() {
            let view = menu.view();
            let outcome = menu.key(key);
            return Some(self.menu_outcome(outcome, view));
        }
        if let Some(answer) = self.toolbar.as_mut().and_then(|toolbar| toolbar.key(key)) {
            self.stale |= answer != Answer::Passed;
            return Some(answer);
        }
        let prompt = self.prompt.as_mut()?;
        let edit = prompt.editor.key(key);
        self.stale |= edit != Edit::Ignored;
        Some(match edit {
            Edit::Submit => Answer::Prompt(self.prompt.take().map(|prompt| prompt.editor.text())),
            Edit::Cancel => {
                self.prompt = None;
                Answer::Prompt(None)
            }
            Edit::Copy(text) => Answer::Copy(text),
            Edit::Edited | Edit::Ignored => Answer::Nothing,
        })
    }

    fn close_dialog(&mut self, answer: DialogAnswer) -> Answer {
        self.stale = true;
        let dialog = self.dialogs.pop_front();
        dialog.map_or(Answer::Nothing, |dialog| {
            Answer::Dialog(dialog.owner, answer)
        })
    }

    fn menu_outcome(&mut self, outcome: Outcome, view: (Option<usize>, usize)) -> Answer {
        match outcome {
            Outcome::Closed(choice) => {
                self.stale = true;
                self.menu
                    .take()
                    .map_or(Answer::Nothing, |menu| Answer::Menu(menu.owner, choice))
            }
            Outcome::Open => {
                self.stale |= self.menu.as_ref().is_some_and(|menu| menu.view() != view);
                Answer::Nothing
            }
        }
    }

    /// Delivers pasted text to whichever chrome text input currently has focus. Returns `true`
    /// if the paste was consumed by chrome.
    pub(crate) fn paste(&mut self, text: &str) -> bool {
        if let Some(dialog) = self.dialogs.front_mut() {
            dialog.paste(text);
        } else if self.menu.is_some() {
            // Swallow paste while a modal menu is open.
        } else if self
            .toolbar
            .as_mut()
            .is_some_and(|toolbar| toolbar.paste(text))
        {
            // Consumed by the focused address bar.
        } else if let Some(prompt) = self.prompt.as_mut() {
            prompt.editor.insert(text);
        } else {
            return false;
        }
        self.stale = true;
        true
    }

    /// Routes a pointer action to the active modal dialog or popup menu.
    pub(crate) fn pointer(&mut self, at: Option<CellPos>, action: Pointer) -> Answer {
        if let Some(dialog) = self.dialogs.front_mut() {
            let answer = at
                .filter(|_| action == Pointer::Press)
                .and_then(|at| dialog.press(at));
            return answer.map_or(Answer::Nothing, |answer| self.close_dialog(answer));
        }
        let Some(menu) = self.menu.as_mut() else {
            return Answer::Nothing;
        };
        let view = menu.view();
        let outcome = match (action, at) {
            (Pointer::Scroll(lines), _) => {
                menu.scroll(lines);
                Outcome::Open
            }
            (_, Some(at)) => menu.pointer(at, action),
            (Pointer::Press, None) => Outcome::Closed(None),
            (_, None) => Outcome::Open,
        };
        self.menu_outcome(outcome, view)
    }

    /// Returns `true` if the chrome currently draws a visible cell at `at`.
    pub(crate) fn shows(&self, at: CellPos) -> bool {
        self.shown.shows(at)
    }

    /// Returns the next timer deadline (when an active notice expires).
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.notice.as_ref().map(|&(_, until)| until)
    }

    pub(crate) fn on_deadline(&mut self, now: Instant) {
        if self.notice.as_ref().is_some_and(|&(_, until)| until <= now) {
            self.notice = None;
            self.stale = true;
        }
    }

    /// Returns the application's text layer.
    pub(crate) fn text_mut(&mut self) -> &mut TextLayer {
        &mut self.text
    }

    /// Returns `true` if chrome widgets or the application's text layer changed since the last
    /// flush.
    pub(crate) fn is_stale(&self) -> bool {
        self.stale || self.text.is_changed()
    }

    /// Recomposes if dirty and emits minimal ANSI updates into `out`. Returns `true` if anything
    /// was written.
    pub(crate) fn write(&mut self, out: &mut Vec<u8>) -> bool {
        let text = self.text.take_changed();
        if std::mem::take(&mut self.stale) || text {
            self.compose();
        }
        cells::update(&mut self.shown, &self.next, &self.beneath, out)
    }

    fn compose(&mut self) {
        self.next.copy_from(self.text.cells());
        let grid = self.next.size();
        let top = if self.toolbar_shown {
            self.toolbar_rows().min(grid.rows)
        } else {
            0
        };
        if let Some(toolbar) = self.toolbar.as_mut().filter(|_| top > 0) {
            toolbar.compose(&mut self.next, grid.cols, &self.palette, self.toolbar_text);
        }
        if let Some(row) = self.status_row.filter(|&row| row < grid.rows) {
            self.compose_status(row, grid.cols);
        } else if top > 0 {
            self.compose_bubbles(top, grid);
        }
        // Place dialogs and menus in the content region between toolbar and status row.
        let end = self.status_row.map_or(grid.rows, |row| row.min(grid.rows));
        let rows = top.min(end)..end;
        if let Some(menu) = self.menu.as_mut() {
            menu.draw(&mut self.next, grid, rows.clone(), &self.palette);
        }
        if let Some(dialog) = self.dialogs.front_mut() {
            let screen = CellRect::new(
                CellPos::new(0, rows.start),
                GridSize::new(grid.cols, rows.end - rows.start),
            );
            dialog.draw(&mut self.next, screen, grid, &self.palette);
        }
    }

    fn hint(&self) -> Option<String> {
        self.link
            .as_ref()
            .map(|link| format!("→ {link}"))
            .or_else(|| self.tooltip.clone())
    }

    /// Picks a screen edge for a floating link/tooltip bubble: bottom-left by default, dodging
    /// to bottom-right (or one row up if the HUD or pointer occupies both) when the pointer
    /// hovers over it.
    fn hint_place(&self, hint: &str) -> (u16, Side) {
        let grid = self.next.size();
        let last = grid.rows.saturating_sub(1);
        let (cols, _) = bubble_size(hint, grid.cols / 2);
        let under = |side: Side| {
            let start = side.start(cols, grid.cols);
            self.pointer.is_some_and(|at| {
                at.row == last && (start..start.saturating_add(cols)).contains(&at.col)
            })
        };
        if !under(Side::Left) {
            (last, Side::Left)
        } else if self.hud.is_none() && !under(Side::Right) {
            (last, Side::Right)
        } else {
            (last.saturating_sub(1), Side::Left)
        }
    }

    /// Renders HUD, link/tooltip hint, and notice as floating bubbles when a toolbar is active
    /// without a dedicated bottom status row.
    fn compose_bubbles(&mut self, top: u16, grid: GridSize) {
        let last = grid.rows.saturating_sub(1);
        if let Some(hud) = self.hud.as_deref().filter(|_| last >= top) {
            let hud = hud.trim().to_owned();
            self.bubble(&hud, last, Side::Right, grid.cols, self.palette.hud);
        }
        if let Some(hint) = self.hint() {
            let ((row, side), style) = (self.hint_place(&hint), self.palette.bubble);
            if row >= top {
                self.bubble(&hint, row, side, grid.cols / 2, style);
            }
        }
        if let Some((notice, _)) = &self.notice {
            let notice = notice.clone();
            let style = self.palette.bubble.bold();
            self.bubble(
                &notice,
                top,
                Side::Right,
                grid.cols.saturating_sub(2),
                style,
            );
        }
    }

    /// Draws a padded single-line bubble aligned to `side` on `row`.
    fn bubble(&mut self, text: &str, row: u16, side: Side, max_cols: u16, style: TextStyle) {
        let grid = self.next.size();
        if row >= grid.rows {
            return;
        }
        let (cols, text) = bubble_size(text, max_cols);
        if cols < 3 {
            return;
        }
        let col = side.start(cols, grid.cols);
        self.next.fill(col, row, cols, ' ', style);
        self.next.text(col + 1, row, cols - 2, &text, style);
    }

    /// Composes the bottom status row: prompt takes precedence, then HUD, then notice/status
    /// paired with a right-aligned link or tooltip hint.
    fn compose_status(&mut self, row: u16, cols: u16) {
        let palette = self.palette;
        if let Some(prompt) = self.prompt.as_mut() {
            self.next.fill(0, row, cols, ' ', palette.status);
            let label = self
                .next
                .text(0, row, cols, &prompt.label, palette.status.bold());
            let looks = Looks {
                text: palette.status,
                cursor: palette.highlight,
                selection: palette.highlight,
            };
            prompt
                .editor
                .draw(&mut self.next, label, row, cols - label, looks);
            return;
        }
        if let Some(hud) = &self.hud {
            self.next.fill(0, row, cols, ' ', palette.hud);
            self.next.text(0, row, cols, hud, palette.hud);
            return;
        }
        self.next.fill(0, row, cols, ' ', palette.status);
        let hint = self.hint();
        let mut left_cols = cols;
        if let Some(hint) = hint {
            let room = usize::from(cols / 2);
            let hint = cells::truncate(&hint, room);
            let width = u16::try_from(cells::text_width(&hint)).unwrap_or(0);
            // Leave a 1-cell margin on the right edge.
            let col = (cols - width).saturating_sub(1);
            self.next.text(col, row, width, &hint, palette.hint);
            left_cols = col.saturating_sub(1);
        }
        let (text, style) = match &self.notice {
            Some((notice, _)) => (notice.as_str(), palette.status.bold()),
            None => (self.status.as_str(), palette.status),
        };
        let text = cells::truncate(text, usize::from(left_cols));
        self.next.text(0, row, left_cols, &text, style);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Left,
    Right,
}

impl Side {
    /// Starting column for a `cols`-wide bubble (left-aligned or 1 cell inside the right edge).
    fn start(self, cols: u16, row_cols: u16) -> u16 {
        match self {
            Self::Left => 0,
            Self::Right => row_cols.saturating_sub(cols + 1),
        }
    }
}

/// Computes the padded bubble width and truncated text fitting inside `max_cols`.
fn bubble_size(text: &str, max_cols: u16) -> (u16, String) {
    let text = cells::truncate(text, usize::from(max_cols.saturating_sub(2)));
    let width = u16::try_from(cells::text_width(&text)).unwrap_or(max_cols);
    (width.saturating_add(2).min(max_cols), text)
}

#[cfg(test)]
mod tests {
    use tgk_core::{Choice, DialogKind, Key, MenuItem, Modifiers, MouseButton, PixelPoint};
    use tgk_term::{MouseKind, MousePosition};

    use super::*;

    fn chrome() -> Chrome {
        Chrome::new(
            GridSize::new(40, 10),
            Palette::new(Rgba8::WHITE, Rgba8::BLACK),
            false,
        )
    }

    fn screen(chrome: &mut Chrome) -> String {
        let mut out = Vec::new();
        chrome.write(&mut out);
        String::from_utf8(out).unwrap().replace('\x1b', "⎋")
    }

    fn row(chrome: &Chrome, row: u16) -> String {
        chrome.shown.row_text(row)
    }

    fn press(key: Key) -> KeyEvent {
        KeyEvent::press(key, Modifiers::NONE)
    }

    #[test]
    fn the_status_row_shows_status_notices_and_hints() {
        let mut chrome = chrome();
        chrome.set_status("Example Domain — https://example.com/");
        assert_eq!(screen(&mut chrome), "", "no status row yet");
        chrome.set_status_row(Some(9));
        assert!(screen(&mut chrome).starts_with("⎋[10;1H⎋[0mExample Domain — "));
        assert_eq!(screen(&mut chrome), "", "drawn once");
        chrome.set_link(Some("https://www.iana.org/domains/example".to_owned()));
        screen(&mut chrome);
        // The hint takes at most half the row; status fills the remaining space.
        assert_eq!(row(&chrome, 9), "Example Domain — … → https://www.iana.…");
        chrome.set_link(None);
        let now = Instant::now();
        chrome.notice("Copied 12 characters", now);
        screen(&mut chrome);
        assert!(row(&chrome, 9).starts_with("Copied 12 characters"));
        assert_eq!(chrome.next_deadline(), Some(now + NOTICE_TIME));
        chrome.on_deadline(now + NOTICE_TIME);
        screen(&mut chrome);
        assert!(row(&chrome, 9).starts_with("Example Domain"));
        chrome.set_hud(Some(" 60 fps".to_owned()));
        assert!(chrome.hud_shown());
        let written = screen(&mut chrome);
        assert!(written.contains("⎋[0;7m"), "reversed: {written}");
        assert_eq!(row(&chrome, 9), " 60 fps");
    }

    #[test]
    fn with_the_toolbar_and_no_status_row_bubbles_say_what_the_status_row_would() {
        let mut chrome = chrome();
        let toolbar = Toolbar {
            address: "https://example.com/".to_owned(),
            ..Toolbar::default()
        };
        chrome.set_toolbar(Some(&toolbar));
        assert_eq!(chrome.toolbar_rows(), 1);
        screen(&mut chrome);
        assert_eq!(row(&chrome, 0), "", "not on the alternate screen yet");
        chrome.set_toolbar_shown(true);
        screen(&mut chrome);
        assert_eq!(row(&chrome, 0), "       https://example.com/");
        // Notice appears top-right directly below the toolbar with 1-cell padding and right margin.
        let now = Instant::now();
        chrome.notice("Zoom 110%", now);
        screen(&mut chrome);
        assert_eq!(row(&chrome, 1), format!("{:>38}", "Zoom 110%"));
        let notice = chrome.shown.cell(29, 1).map(|cell| cell.style);
        assert_eq!(notice, Some(chrome.palette.bubble.bold()));
        // Link preview starts at bottom-left, capped at half the row width.
        chrome.set_link(Some("https://www.iana.org/domains/example".to_owned()));
        screen(&mut chrome);
        assert_eq!(row(&chrome, 9), " → https://www.ian…");
        assert!(chrome.shows(CellPos::new(0, 9)));
        // Dodges to bottom-right when hovered.
        chrome.set_pointer(Some(CellPos::new(3, 9)));
        assert!(chrome.is_stale());
        screen(&mut chrome);
        assert_eq!(row(&chrome, 9), format!("{:>38}", "→ https://www.ian…"));
        // Moves back to bottom-left once the pointer leaves.
        chrome.set_pointer(Some(CellPos::new(30, 9)));
        assert!(chrome.is_stale());
        screen(&mut chrome);
        assert_eq!(row(&chrome, 9), " → https://www.ian…");
        chrome.set_pointer(Some(CellPos::new(30, 4)));
        assert!(!chrome.is_stale(), "pointer is clear of the bubble");
        // Moves up one row when the pointer overlaps both sides.
        chrome.set_pointer(Some(CellPos::new(19, 9)));
        screen(&mut chrome);
        assert_eq!(row(&chrome, 8), " → https://www.ian…");
        assert_eq!(row(&chrome, 9), "");
        // HUD appears at bottom-right.
        chrome.set_link(None);
        chrome.on_deadline(now + NOTICE_TIME);
        chrome.set_hud(Some(" 60 fps".to_owned()));
        screen(&mut chrome);
        assert_eq!(row(&chrome, 1), "");
        assert_eq!(row(&chrome, 9), format!("{:>38}", "60 fps"));
        // With the HUD at bottom-right, a hovered link preview moves up a row instead.
        chrome.set_link(Some("https://www.iana.org/".to_owned()));
        chrome.set_pointer(Some(CellPos::new(3, 9)));
        screen(&mut chrome);
        assert_eq!(row(&chrome, 8), " → https://www.ian…");
        assert_eq!(row(&chrome, 9), format!("{:>38}", "60 fps"));
        // Bubbles never overwrite the toolbar row on short terminals.
        assert_eq!(chrome.resize(GridSize::new(40, 2)), None);
        chrome.set_pointer(Some(CellPos::new(3, 1)));
        screen(&mut chrome);
        assert_eq!(row(&chrome, 0), "       https://example.com/");
        assert_eq!(row(&chrome, 1), format!("{:>38}", "60 fps"));
        assert_eq!(chrome.resize(GridSize::new(40, 1)), None);
        screen(&mut chrome);
        assert_eq!(row(&chrome, 0), "       https://example.com/");
        assert_eq!(chrome.resize(GridSize::new(40, 10)), None);
        chrome.set_link(None);
        // Removing the toolbar clears all toolbar-mode bubbles.
        chrome.set_toolbar(None);
        screen(&mut chrome);
        assert_eq!(
            (row(&chrome, 0), row(&chrome, 9)),
            (String::new(), String::new())
        );
    }

    #[test]
    fn the_toolbar_takes_the_keyboard_while_its_field_has_the_focus() {
        let mut chrome = chrome();
        assert!(!chrome.focus_address(), "no toolbar");
        let toolbar = Toolbar {
            address: "https://example.com/".to_owned(),
            ..Toolbar::default()
        };
        chrome.set_toolbar(Some(&toolbar));
        assert!(!chrome.focus_address(), "not on the screen");
        chrome.set_toolbar_shown(true);
        assert_eq!(chrome.key(&press(Key::Char('a'))), None);
        assert!(chrome.focus_address());
        assert!(chrome.has_keyboard());
        assert!(chrome.paste("kitty.org"));
        screen(&mut chrome);
        assert_eq!(row(&chrome, 0), "       kitty.org");
        assert_eq!(
            chrome.key(&press(Key::Enter)),
            Some(Answer::Toolbar(ToolbarAction::Go("kitty.org".to_owned())))
        );
        assert!(!chrome.has_keyboard());
        screen(&mut chrome);
        assert_eq!(row(&chrome, 0), "       https://example.com/");
    }

    #[test]
    fn a_dialog_that_opens_takes_the_pointer_from_the_toolbar() {
        let mut chrome = chrome();
        let toolbar = Toolbar {
            back: true,
            ..Toolbar::default()
        };
        chrome.set_toolbar(Some(&toolbar));
        chrome.set_toolbar_shown(true);
        let cell = CellSize::new(16, 32);
        let backdrop = |frame: &FrameBuffer| {
            let [b, g, r, _] = frame.view().span(4, 16, 1).try_into().unwrap();
            Rgba8::opaque(r, g, b)
        };
        // Hovering the Back button highlights it.
        let mouse = MouseEvent {
            kind: MouseKind::Move(None),
            modifiers: Modifiers::NONE,
            position: MousePosition::Pixel { x: 10, y: 10 },
        };
        let spot = Spot {
            pixels: (10, 10),
            cell: Some(CellPos::new(0, 0)),
            col: 0.625,
        };
        chrome.toolbar_mouse(&mouse, spot, 2.0, Instant::now());
        let lit = chrome.paint_toolbar(cell).expect("painted");
        assert_eq!(backdrop(&lit), chrome.palette.toolbar.hover);
        // Opening a dialog clears the toolbar hover highlight.
        let dialog = Dialog {
            kind: DialogKind::Alert,
            message: "Saved.".to_owned(),
        };
        chrome.open_dialog(SurfaceId(1), dialog);
        let unlit = chrome.paint_toolbar(cell).expect("painted again");
        assert_eq!(backdrop(&unlit), chrome.palette.toolbar.background);
    }

    #[test]
    fn the_pointer_over_the_toolbar_redraws_its_cells_only_where_they_change() {
        let mut chrome = chrome();
        chrome.set_toolbar(Some(&Toolbar::default()));
        chrome.set_toolbar_shown(true);
        screen(&mut chrome);
        let over = |chrome: &mut Chrome, x: i32, kind| {
            let mouse = MouseEvent {
                kind,
                modifiers: Modifiers::NONE,
                position: MousePosition::Pixel { x, y: 10 },
            };
            #[expect(clippy::cast_precision_loss, reason = "small test coordinates")]
            let spot = Spot {
                pixels: (i64::from(x), 10),
                cell: Some(CellPos::new(u16::try_from(x).unwrap() / 16, 0)),
                col: x as f32 / 16.0,
            };
            chrome.toolbar_mouse(&mouse, spot, 2.0, Instant::now())
        };
        // Hovering buttons only updates the bitmap, not the text cell layer.
        assert_eq!(
            over(&mut chrome, 10, MouseKind::Move(None)),
            Some(Answer::Nothing)
        );
        assert_eq!(
            over(&mut chrome, 40, MouseKind::Move(None)),
            Some(Answer::Nothing)
        );
        assert!(!chrome.is_stale());
        // Moving into or clicking the address field marks the cell layer dirty.
        over(&mut chrome, 300, MouseKind::Move(None));
        assert!(chrome.is_stale());
        screen(&mut chrome);
        over(&mut chrome, 300, MouseKind::Press(MouseButton::Left));
        assert!(chrome.is_stale() && chrome.has_keyboard());
        // Opening a dialog drops any active toolbar button capture.
        over(&mut chrome, 300, MouseKind::Release(MouseButton::Left));
        over(&mut chrome, 40, MouseKind::Press(MouseButton::Left));
        let dialog = Dialog {
            kind: DialogKind::Alert,
            message: "Saved.".to_owned(),
        };
        chrome.open_dialog(SurfaceId(1), dialog);
        let off = MouseEvent {
            kind: MouseKind::Move(Some(MouseButton::Left)),
            modifiers: Modifiers::NONE,
            position: MousePosition::Pixel { x: 40, y: 200 },
        };
        let spot = Spot {
            pixels: (40, 200),
            cell: Some(CellPos::new(2, 6)),
            col: 2.5,
        };
        assert_eq!(chrome.toolbar_mouse(&off, spot, 2.0, Instant::now()), None);
    }

    #[test]
    fn the_prompt_edits_a_line_in_the_status_row() {
        let mut chrome = chrome();
        chrome.set_status_row(Some(9));
        assert_eq!(chrome.key(&press(Key::Char('a'))), None, "not open");
        chrome.open_prompt("Go to: ", "example.com");
        assert!(chrome.prompt_open());
        // Initial text starts selected; End collapses selection to keep it.
        assert_eq!(chrome.key(&press(Key::End)), Some(Answer::Nothing));
        assert_eq!(chrome.key(&press(Key::Backspace)), Some(Answer::Nothing));
        assert!(chrome.paste("rg"));
        screen(&mut chrome);
        assert_eq!(row(&chrome, 9), "Go to: example.corg");
        assert_eq!(
            chrome.key(&press(Key::Enter)),
            Some(Answer::Prompt(Some("example.corg".to_owned())))
        );
        assert!(!chrome.prompt_open());
        chrome.open_prompt("Go to: ", "");
        assert_eq!(chrome.key(&press(Key::Escape)), Some(Answer::Prompt(None)));
        assert!(!chrome.paste("x"));
    }

    #[test]
    fn dialogs_come_one_at_a_time_and_take_input_first() {
        let mut chrome = chrome();
        chrome.set_status_row(Some(9));
        chrome.open_prompt("Go to: ", "");
        chrome.open_dialog(
            SurfaceId(1),
            Dialog {
                kind: DialogKind::Alert,
                message: "first".to_owned(),
            },
        );
        chrome.open_dialog(
            SurfaceId(2),
            Dialog {
                kind: DialogKind::Confirm,
                message: "second".to_owned(),
            },
        );
        assert!(chrome.is_modal());
        screen(&mut chrome);
        assert!((0..10).any(|line| row(&chrome, line).contains("first")));
        assert_eq!(
            chrome.key(&press(Key::Enter)),
            Some(Answer::Dialog(
                SurfaceId(1),
                DialogAnswer::Accept(String::new())
            ))
        );
        screen(&mut chrome);
        assert!((0..10).any(|line| row(&chrome, line).contains("second")));
        // Pressing elsewhere does nothing while a dialog is open.
        assert_eq!(
            chrome.pointer(Some(CellPos::new(0, 0)), Pointer::Press),
            Answer::Nothing
        );
        chrome.forget(SurfaceId(2));
        assert!(!chrome.is_modal());
        screen(&mut chrome);
        assert!(
            !(0..9).any(|line| row(&chrome, line).contains("second")),
            "erased"
        );
        assert_eq!(row(&chrome, 3), "", "the cells are the terminal's again");
        // The prompt has the keys again.
        assert_eq!(chrome.key(&press(Key::Escape)), Some(Answer::Prompt(None)));
    }

    #[test]
    fn menus_close_with_a_choice_or_none() {
        let mut chrome = chrome();
        let menu = Menu {
            position: PixelPoint::ORIGIN,
            min_width: 0,
            items: vec![MenuItem::Choice(Choice {
                id: 7,
                label: "Seven".to_owned(),
                selected: false,
                enabled: true,
            })],
        };
        assert_eq!(
            chrome.open_menu(SurfaceId(1), &menu, CellPos::new(2, 2), 8),
            None
        );
        assert_eq!(
            chrome.open_menu(SurfaceId(1), &menu, CellPos::new(2, 2), 8),
            Some(Answer::Menu(SurfaceId(1), None)),
            "the first closes"
        );
        screen(&mut chrome);
        assert_eq!(
            chrome.pointer(Some(CellPos::new(5, 3)), Pointer::Press),
            Answer::Menu(SurfaceId(1), Some(7))
        );
        chrome.open_menu(SurfaceId(1), &menu, CellPos::new(2, 2), 8);
        assert_eq!(
            chrome.resize(GridSize::new(30, 10)),
            Some(Answer::Menu(SurfaceId(1), None))
        );
        assert_eq!(
            chrome.pointer(None, Pointer::Press),
            Answer::Nothing,
            "nothing open"
        );
    }

    #[test]
    fn the_applications_text_lies_beneath_the_status_row() {
        let mut chrome = chrome();
        chrome.set_status_row(Some(9));
        chrome.write(&mut Vec::new());
        assert!(!chrome.is_stale());
        let style = TextStyle::new().bold();
        chrome.text_mut().print(0, 8, "above the status row", style);
        chrome.text_mut().print(0, 9, "under the status row", style);
        assert!(chrome.is_stale());
        let written = screen(&mut chrome);
        assert!(written.contains("⎋[0;1mabove the status row"), "{written}");
        assert!(!written.contains("under"), "{written}");
        assert!(!chrome.is_stale());
        chrome.text_mut().clear();
        assert!(screen(&mut chrome).starts_with("⎋[9;1H⎋[0m     "));
    }

    #[test]
    fn placeholder_text_hides_the_chromes_cells_only_where_it_is_written() {
        let mut chrome = chrome();
        chrome.text_mut().print(0, 1, "title", TextStyle::new());
        chrome.text_mut().print(0, 9, "key hints", TextStyle::new());
        screen(&mut chrome);
        // Placeholder text on the bottom two rows covers the key hints, not the title.
        chrome.invalidate_rect(CellRect::new(CellPos::new(0, 8), GridSize::new(40, 2)));
        assert_eq!(screen(&mut chrome), "⎋[10;1H⎋[0mkey hints⎋[0m");
    }

    #[test]
    fn only_changes_mark_the_chrome_stale() {
        let mut chrome = chrome();
        chrome.open_prompt("Go to: ", "example.com");
        screen(&mut chrome);
        // Key releases and bare modifier presses are consumed without dirtying the layer.
        let release = press(Key::Char('a')).release();
        assert_eq!(chrome.key(&release), Some(Answer::Nothing));
        let shift = press(Key::Modifier(tgk_core::ModifierKey::LeftShift));
        assert_eq!(chrome.key(&shift), Some(Answer::Nothing));
        assert_eq!(chrome.key(&press(Key::F(9))), Some(Answer::Nothing));
        assert!(!chrome.is_stale());
        assert_eq!(chrome.key(&press(Key::Backspace)), Some(Answer::Nothing));
        assert!(chrome.is_stale());
        screen(&mut chrome);
        let menu = Menu {
            position: PixelPoint::ORIGIN,
            min_width: 0,
            items: (1..=3)
                .map(|id| {
                    MenuItem::Choice(Choice {
                        id,
                        label: format!("Choice {id}"),
                        selected: id == 1,
                        enabled: true,
                    })
                })
                .collect(),
        };
        chrome.open_menu(SurfaceId(1), &menu, CellPos::new(2, 2), 8);
        screen(&mut chrome);
        // Hovering outside or over the already-highlighted item leaves the layer clean.
        chrome.pointer(Some(CellPos::new(30, 8)), Pointer::Move);
        chrome.pointer(Some(CellPos::new(5, 3)), Pointer::Move);
        assert!(!chrome.is_stale());
        chrome.pointer(Some(CellPos::new(5, 4)), Pointer::Move);
        assert!(chrome.is_stale());
    }
}
