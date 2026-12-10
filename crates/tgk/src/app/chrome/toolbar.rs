//! Browser-style top toolbar with Back, Forward, Reload/Stop buttons, and an editable address bar.
//!
//! Icons, button pills, the rounded address field, focus ring, selection highlight, and caret are
//! rasterized to a 1-row pixel image placed underneath the text grid. The address and page title
//! are drawn on top as normal terminal text so they render in the terminal's own font.

use std::ops::Range;
use std::time::Instant;

use tgk_core::{
    CellPos, CellSize, FrameBuffer, KeyEvent, MouseButton, PixelSize, PointerShape, Rgba8,
};
use tgk_term::{Modifiers, MouseEvent, MouseKind};

use super::cells::{self, Layer, Style};
use super::editor::{Edit, LineEditor, Looks, Marks};
use super::paint::{self, Canvas, Known, Point, Rect, point};
use super::{Answer, Palette, ToolbarColors};
use crate::app::router::Clicks;

/// State displayed by the top toolbar.
///
/// Pass this to [`App::set_toolbar`](crate::App::set_toolbar) whenever navigation state changes.
/// While the user is actively editing the address bar, updating `address` does not overwrite
/// their in-progress input.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Toolbar {
    /// URL or location displayed in the address bar when not being edited.
    pub address: String,
    /// Page or document title shown on the right side of the address bar when space permits.
    pub title: String,
    /// Enables the Back button when `true`.
    pub back: bool,
    /// Enables the Forward button when `true`.
    pub forward: bool,
    /// Switches the Reload button into a Stop button while content is loading.
    pub loading: bool,
}

/// User action triggered from the toolbar, delivered via [`Event::Toolbar`](crate::Event::Toolbar).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ToolbarAction {
    /// The user clicked the Back button.
    Back,
    /// The user clicked the Forward button.
    Forward,
    /// The user clicked the Reload button.
    Reload,
    /// The user clicked the Stop button (shown while [`Toolbar::loading`] is `true`).
    Stop,
    /// The user edited the address bar and pressed Enter.
    Go(String),
}

/// Interactive region of the toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Back,
    Forward,
    Reload,
    Field,
}

const BUTTONS: [Part; 3] = [Part::Back, Part::Forward, Part::Reload];

/// Width of each toolbar button in terminal columns.
const BUTTON_COLS: u16 = 2;

/// First column of the address bar text (leaves half a cell of padding after the buttons).
#[expect(clippy::cast_possible_truncation, reason = "only three buttons")]
const TEXT_COL: u16 = BUTTON_COLS * BUTTONS.len() as u16 + 1;

/// Column range available for address bar text on a `cols`-wide row, leaving a 1-column right
/// margin for the field's rounded right cap.
fn text_cells(cols: u16) -> Option<Range<u16>> {
    let end = cols.checked_sub(1)?;
    (end > TEXT_COL).then_some(TEXT_COL..end)
}

/// Hit-tests column `col` against the toolbar buttons and address field.
fn part_at(col: u16, cols: u16) -> Option<Part> {
    if col >= cols {
        return None;
    }
    BUTTONS
        .get(usize::from(col / BUTTON_COLS))
        .copied()
        .or_else(|| text_cells(cols).map(|_| Part::Field))
}

fn enabled(part: Part, back: bool, forward: bool) -> bool {
    match part {
        Part::Back => back,
        Part::Forward => forward,
        Part::Reload | Part::Field => true,
    }
}

fn field_fill(colors: &ToolbarColors, hovered: bool) -> Rgba8 {
    if hovered {
        colors.field_hover
    } else {
        colors.field
    }
}

/// Pointer coordinates normalized for toolbar hit-testing and text selection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Spot {
    /// Device-pixel coordinates from the grid's top-left corner (for multi-click detection).
    pub(crate) pixels: (i64, i64),
    /// Terminal cell under the pointer, if in bounds.
    pub(crate) cell: Option<CellPos>,
    /// Fractional column offset from the left edge of the grid.
    pub(crate) col: f32,
}

/// Visual fingerprint of the rendered toolbar bitmap; repainted only when this changes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Look {
    cols: u16,
    cell: CellSize,
    back: bool,
    forward: bool,
    loading: bool,
    hover: Option<Part>,
    pressed: Option<Part>,
    focus: Option<Marks>,
}

/// Internal runtime state for the toolbar widget.
#[derive(Debug)]
pub(crate) struct ToolbarState {
    toolbar: Toolbar,
    /// Active line editor while the address field has keyboard focus.
    editor: Option<LineEditor>,
    /// Region currently under the pointer.
    hover: Option<Part>,
    /// Region where the left mouse button was pressed and is still held.
    pressed: Option<Part>,
    /// Fractional column where the focusing click landed; dragging past that character edge
    /// switches from the initial select-all to a drag selection.
    drag_from: Option<f32>,
    clicks: Clicks,
    /// Set when pointer interactions change the address field's text, cursor, or selection.
    redraw: bool,
    /// Tracks whether the address cells were last composed with hover background fill (needed in
    /// opaque/placeholder mode).
    drawn_hover: bool,
    /// Last painted [`Look`], used to skip redundant rasterization.
    painted: Option<Look>,
}

impl ToolbarState {
    pub(crate) fn new(toolbar: Toolbar) -> Self {
        Self {
            toolbar,
            editor: None,
            hover: None,
            pressed: None,
            drag_from: None,
            clicks: Clicks::default(),
            redraw: false,
            drawn_hover: false,
            painted: None,
        }
    }

    /// Updates the toolbar model, returning `true` if anything changed. Does not disturb an
    /// active address-bar edit.
    pub(crate) fn set(&mut self, toolbar: &Toolbar) -> bool {
        if self.toolbar == *toolbar {
            return false;
        }
        toolbar.clone_into(&mut self.toolbar);
        true
    }

    pub(crate) fn has_focus(&self) -> bool {
        self.editor.is_some()
    }

    /// Focuses the address field and selects all of its text (like Cmd+L / Ctrl+L in a browser).
    pub(crate) fn focus(&mut self) {
        match self.editor.as_mut() {
            Some(editor) => editor.select_all(),
            None => self.editor = Some(LineEditor::new(&self.toolbar.address)),
        }
        self.redraw = true;
    }

    /// Removes focus from the address field and restores the current URL display.
    pub(crate) fn blur(&mut self) {
        self.redraw |= self.editor.take().is_some();
        if self.pressed == Some(Part::Field) {
            self.release();
        }
    }

    /// Clears any captured mouse press (for example, when a modal dialog steals focus).
    pub(crate) fn release(&mut self) {
        self.pressed = None;
        self.drag_from = None;
    }

    /// Returns `true` if the address text layer needs to be recomposed, and clears the flag.
    pub(crate) fn take_redraw(&mut self) -> bool {
        std::mem::take(&mut self.redraw) || self.field_hovered() != self.drawn_hover
    }

    /// Handles a key event while the address field is focused, or returns `None` if unfocused.
    pub(crate) fn key(&mut self, key: &KeyEvent) -> Option<Answer> {
        let editor = self.editor.as_mut()?;
        Some(match editor.key(key) {
            Edit::Submit => {
                let address = editor.text();
                self.blur();
                if address.trim().is_empty() {
                    Answer::Nothing
                } else {
                    Answer::Toolbar(ToolbarAction::Go(address))
                }
            }
            Edit::Cancel => {
                self.blur();
                Answer::Nothing
            }
            Edit::Copy(text) => Answer::Copy(text),
            Edit::Edited => Answer::Nothing,
            Edit::Ignored => Answer::Passed,
        })
    }

    /// Inserts pasted text into the address field if focused. Returns `true` if handled.
    pub(crate) fn paste(&mut self, text: &str) -> bool {
        let Some(editor) = self.editor.as_mut() else {
            return false;
        };
        editor.insert(text);
        true
    }

    /// Handles a mouse event on (or captured by) the toolbar, returning `None` if the event
    /// belongs to content below. Clicking outside the toolbar blurs the address field.
    pub(crate) fn mouse(
        &mut self,
        mouse: &MouseEvent,
        spot: Spot,
        cols: u16,
        ratio: f32,
        now: Instant,
    ) -> Option<Answer> {
        let over = spot.cell.filter(|cell| cell.row == 0 && cell.col < cols);
        // Clear any stuck press if the button was released outside the terminal window.
        if mouse.kind == MouseKind::Move(None) {
            self.release();
        }
        if over.is_none() && self.pressed.is_none() {
            if matches!(mouse.kind, MouseKind::Press(_)) {
                self.blur();
            }
            self.hover = None;
            return None;
        }
        let (back, forward) = (self.toolbar.back, self.toolbar.forward);
        let part = over
            .and_then(|cell| part_at(cell.col, cols))
            .filter(|&part| enabled(part, back, forward));
        let into_text = spot.col - f32::from(TEXT_COL);
        match mouse.kind {
            MouseKind::Press(MouseButton::Left) if self.pressed.is_none() => {
                let clicks = self
                    .clicks
                    .press(MouseButton::Left, spot.pixels, ratio, now);
                self.hover = part;
                self.pressed = part;
                if part != Some(Part::Field) {
                    self.blur();
                    return Some(Answer::Nothing);
                }
                self.redraw = true;
                if let Some(editor) = self.editor.as_mut() {
                    let shift = mouse.modifiers.contains(Modifiers::SHIFT);
                    editor.press(into_text, clicks, shift);
                } else {
                    // Focusing click selects all text unless the user drags across a char edge.
                    self.focus();
                    self.drag_from = Some(into_text);
                }
            }
            MouseKind::Move(held) => {
                self.hover = part;
                if held.is_some()
                    && self.pressed == Some(Part::Field)
                    && let Some(editor) = self.editor.as_mut()
                {
                    match self.drag_from {
                        // Ignore slight pointer jitter within the same character edge.
                        Some(from) if editor.edge_at(from) == editor.edge_at(into_text) => {}
                        Some(from) => {
                            editor.press(from, 1, false);
                            editor.drag(into_text);
                            self.drag_from = None;
                            self.redraw = true;
                        }
                        None => self.redraw |= editor.drag(into_text),
                    }
                }
            }
            MouseKind::Release(MouseButton::Left) => {
                self.drag_from = None;
                let pressed = self.pressed.take();
                self.hover = part;
                let action = match pressed.filter(|&pressed| part == Some(pressed)) {
                    Some(Part::Back) => ToolbarAction::Back,
                    Some(Part::Forward) => ToolbarAction::Forward,
                    Some(Part::Reload) if self.toolbar.loading => ToolbarAction::Stop,
                    Some(Part::Reload) => ToolbarAction::Reload,
                    Some(Part::Field) | None => return Some(Answer::Nothing),
                };
                return Some(Answer::Toolbar(action));
            }
            _ => {}
        }
        Some(Answer::Nothing)
    }

    /// Clears hover state when the pointer moves off the toolbar.
    pub(crate) fn pointer_left(&mut self) {
        self.hover = None;
    }

    /// Returns the part that should show a hover highlight (suppressed while another button is
    /// pressed or while the field is focused).
    fn shown_hover(&self) -> Option<Part> {
        self.hover.filter(|&part| {
            self.pressed.is_none_or(|pressed| pressed == part)
                && !(part == Part::Field && self.editor.is_some())
        })
    }

    fn field_hovered(&self) -> bool {
        self.shown_hover() == Some(Part::Field)
    }

    /// Returns the pointer cursor shape for `cell` on the toolbar, or `None` when off-toolbar.
    pub(crate) fn pointer_shape(&self, cell: Option<CellPos>, cols: u16) -> Option<PointerShape> {
        if self.pressed == Some(Part::Field) {
            return Some(PointerShape::Text);
        }
        let cell = cell.filter(|cell| cell.row == 0)?;
        Some(match part_at(cell.col, cols) {
            Some(Part::Field) => PointerShape::Text,
            _ => PointerShape::Default,
        })
    }

    /// Draws the address bar text (and right-aligned page title) onto row 0 of `layer`.
    ///
    /// When `opaque` is `true` (Unicode placeholder mode, where the toolbar image cannot sit
    /// behind text cells), cells are painted with explicit background colors for the field fill,
    /// selection, and cursor.
    pub(crate) fn compose(
        &mut self,
        layer: &mut Layer,
        cols: u16,
        palette: &Palette,
        opaque: bool,
    ) {
        let hovered = self.field_hovered();
        self.drawn_hover = hovered;
        let Some(text) = text_cells(cols) else {
            return;
        };
        let room = text.end - text.start;
        let colors = &palette.toolbar;
        let fill = field_fill(colors, hovered);
        let on = |style: Style, bg: Rgba8| {
            if opaque {
                Style {
                    bg: Some(bg),
                    ..style
                }
            } else {
                style
            }
        };
        if let Some(editor) = self.editor.as_mut() {
            if opaque {
                let looks = Looks {
                    text: on(colors.text, fill),
                    cursor: Style::colors(fill, colors.caret),
                    selection: Style::colors(colors.caret, colors.selection),
                };
                editor.draw(layer, text.start, 0, room, looks);
            } else {
                let view = editor.view(room);
                layer.text(text.start, 0, room, &view.text, colors.text);
            }
            return;
        }
        if opaque {
            layer.fill(text.start, 0, room, ' ', on(Style::default(), fill));
        }
        let address = &self.toolbar.address;
        // Highlight the whole address if it has no URL host component.
        let (before, host, after) = split_address(address).unwrap_or(("", address, ""));
        let title = self.toolbar.title.trim();
        let (address_cols, title_cols) = share(
            cells::text_width(before) + cells::text_width(host) + cells::text_width(after),
            cells::text_width(title),
            usize::from(room),
        );
        let address = cells::truncate(&format!("{before}{host}{after}"), address_cols);
        let mut col = text.start;
        let mut left = address.as_str();
        for (part, style) in [
            (before, colors.muted),
            (host, colors.text),
            (after, colors.muted),
        ] {
            let shown: String = left.chars().take(part.chars().count()).collect();
            left = &left[shown.len()..];
            col += layer.text(col, 0, text.end - col, &shown, on(style, fill));
        }
        layer.text(col, 0, text.end - col, left, on(colors.muted, fill));
        if title_cols > 0 {
            let title = cells::truncate(title, title_cols);
            let width = u16::try_from(cells::text_width(&title)).unwrap_or(0);
            layer.text(text.end - width, 0, width, &title, on(colors.title, fill));
        }
    }

    /// Rasterizes the toolbar bitmap if its visual state has changed since the last paint.
    pub(crate) fn paint(
        &mut self,
        cols: u16,
        cell: CellSize,
        palette: &Palette,
    ) -> Option<FrameBuffer> {
        let room = text_cells(cols).map_or(0, |text| text.end - text.start);
        let look = Look {
            cols,
            cell,
            back: self.toolbar.back,
            forward: self.toolbar.forward,
            loading: self.toolbar.loading,
            hover: self.shown_hover(),
            pressed: self.pressed.filter(|&part| part != Part::Field),
            focus: self.editor.as_mut().map(|editor| editor.marks(room)),
        };
        if self.painted.as_ref() == Some(&look) {
            return None;
        }
        let frame = paint_look(&look, palette);
        self.painted = Some(look);
        Some(frame)
    }

    /// Forces the toolbar bitmap to be repainted on the next frame.
    pub(crate) fn repaint(&mut self) {
        self.painted = None;
    }
}

/// Splits `room` columns between an address and a right-aligned title separated by a 3-cell gap.
///
/// When both don't fit together, the title gets up to 40% of the field (or whatever space the
/// full address leaves, if larger), and is omitted if it would shrink below 8 cells.
fn share(address: usize, title: usize, room: usize) -> (usize, usize) {
    const GAP: usize = 3;
    if title == 0 || address + GAP + title <= room {
        return (
            room.min(address),
            title.min(room.saturating_sub(address + GAP)),
        );
    }
    let cols = (room * 2 / 5)
        .max(room.saturating_sub(address + GAP))
        .min(title);
    if cols < title.min(8) || cols + GAP > room {
        return (room, 0);
    }
    (room - cols - GAP, cols)
}

/// Splits `address` into `(before_host, host, after_host)` so the host can be highlighted.
///
/// Returns `None` for URLs without a standard scheme + host authority (such as `file://`,
/// `about:blank`, or `data:` URLs).
fn split_address(address: &str) -> Option<(&str, &str, &str)> {
    let (scheme, rest) = address.split_once("://")?;
    // Validate RFC 3986 scheme syntax so arbitrary strings containing `://` aren't misparsed.
    let mut chars = scheme.chars();
    let scheme_like = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    if !scheme_like {
        return None;
    }
    // Strip userinfo (`user:pass@`) before extracting the host.
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let start = rest[..end].rfind('@').map_or(0, |at| at + 1);
    (start < end).then(|| {
        let (before, rest) = address.split_at(scheme.len() + "://".len() + start);
        let (host, after) = rest.split_at(end - start);
        (before, host, after)
    })
}

/// Pixel layout metrics derived from the terminal cell size.
#[derive(Debug, Clone, Copy)]
struct Metrics {
    width: f32,
    height: f32,
    top: f32,
    bottom: f32,
    /// Stroke width for icons and focus ring, scaled to cell height.
    line: f32,
}

impl Metrics {
    fn new(cell: CellSize) -> Self {
        #[expect(clippy::cast_precision_loss, reason = "cell dimensions fit in f32")]
        let (width, height) = (cell.width_px as f32, cell.height_px as f32);
        let inset = (height * 0.09).round().max(1.0);
        Self {
            width,
            height,
            top: inset,
            bottom: height - inset,
            line: (height * 0.072).max(1.0),
        }
    }
}

fn paint_look(look: &Look, palette: &Palette) -> FrameBuffer {
    let cell = look.cell;
    let size = PixelSize::new(u32::from(look.cols) * cell.width_px, cell.height_px.max(1));
    let mut canvas = Canvas::new(size, palette.toolbar.background);
    let metrics = Metrics::new(cell);
    for (index, &part) in BUTTONS.iter().enumerate() {
        paint_button(&mut canvas, look, index, part, metrics, palette);
    }
    paint_field(&mut canvas, look, metrics, palette);
    canvas.into_frame()
}

fn paint_button(
    canvas: &mut Canvas,
    look: &Look,
    index: usize,
    part: Part,
    metrics: Metrics,
    palette: &Palette,
) {
    let colors = &palette.toolbar;
    let Metrics {
        width,
        height,
        top,
        bottom,
        line,
    } = metrics;
    #[expect(clippy::cast_precision_loss, reason = "only three buttons")]
    let left = (index as f32) * f32::from(BUTTON_COLS) * width;
    let right = left + f32::from(BUTTON_COLS) * width;
    if right > f32::from(look.cols) * width {
        return;
    }
    let enabled = enabled(part, look.back, look.forward);
    let pressed = enabled && look.pressed == Some(part);
    let hovered = enabled && look.hover == Some(part);
    if pressed || hovered {
        let backdrop = Rect {
            left: left + top / 2.0,
            top,
            right: right - top / 2.0,
            bottom,
        };
        let color = if pressed && hovered {
            colors.pressed
        } else {
            colors.hover
        };
        let radius = backdrop.height() / 2.0;
        canvas.fill(backdrop, color, |p| {
            paint::rounded_rect(p, backdrop, radius)
        });
    }
    let color = if !enabled {
        colors.icon_disabled
    } else if hovered || pressed {
        colors.icon_hover
    } else {
        colors.icon
    };
    let icon = match part {
        Part::Back => Icon::Back,
        Part::Forward => Icon::Forward,
        Part::Reload if look.loading => Icon::Stop,
        Part::Reload | Part::Field => Icon::Reload,
    };
    let center = point(f32::midpoint(left, right), height / 2.0);
    icon.paint(canvas, center, height * 0.54, line, color);
}

fn paint_field(canvas: &mut Canvas, look: &Look, metrics: Metrics, palette: &Palette) {
    let colors = &palette.toolbar;
    let Some(text) = text_cells(look.cols) else {
        return;
    };
    let Metrics {
        width,
        top,
        bottom,
        line,
        ..
    } = metrics;
    let field = Rect {
        left: (f32::from(text.start) - 0.5) * width,
        top,
        right: (f32::from(text.end) + 0.5) * width,
        bottom,
    };
    let radius = field.height() * 0.3;
    let fill = field_fill(colors, look.hover == Some(Part::Field));
    // Skip SDF evaluation inside the straight middle section of the pill.
    let straight = Rect {
        left: field.left + radius,
        right: field.right - radius,
        ..field
    };
    let known = Known {
        covered: Some(straight),
        clear: None,
    };
    canvas.fill_knowing(field, fill, known, |p| {
        paint::rounded_rect(p, field, radius)
    });
    let Some(Marks { cursor, selection }) = &look.focus else {
        return;
    };
    // Skip SDF evaluation in the empty interior of the focus ring.
    let ring = (line * 0.75).max(1.0);
    let known = Known {
        covered: None,
        clear: Some(straight.inset(ring + 1.0)),
    };
    canvas.fill_knowing(field, colors.ring, known, |p| {
        let distance = paint::rounded_rect(p, field, radius);
        distance.max(-distance - ring)
    });
    let x = |cell: u16| (f32::from(text.start) + f32::from(cell)) * width;
    if let Some(selection) = selection {
        let band = Rect {
            left: x(selection.start),
            right: x(selection.end),
            ..field.inset(ring * 2.0)
        };
        canvas.fill(band, colors.selection, |p| {
            paint::rounded_rect(p, band, line)
        });
    } else {
        let edge = x(*cursor);
        let caret = Rect {
            left: edge - ring / 2.0,
            right: edge + ring / 2.0,
            ..field.inset(field.height() * 0.18)
        };
        canvas.fill(caret, colors.caret, |p| paint::rounded_rect(p, caret, 0.0));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Icon {
    Back,
    Forward,
    Reload,
    Stop,
}

impl Icon {
    fn paint(
        self,
        canvas: &mut Canvas,
        center: Point,
        size: f32,
        line: f32,
        color: tgk_core::Rgba8,
    ) {
        let half = size / 2.0;
        let bounds = Rect {
            left: center.x - half - line,
            top: center.y - half - line,
            right: center.x + half + line,
            bottom: center.y + half + line,
        };
        let at = |x: f32, y: f32| point(center.x + x * half, center.y + y * half);
        let stroke = line / 2.0;
        match self {
            Self::Back | Self::Forward => {
                let sign = if self == Self::Back { -1.0 } else { 1.0 };
                let (tail, tip) = (at(-0.8 * sign, 0.0), at(0.8 * sign, 0.0));
                let head = |y: f32| at(0.05 * sign, y);
                canvas.fill(bounds, color, |p| {
                    paint::segment(p, tail, tip)
                        .min(paint::segment(p, tip, head(-0.75)))
                        .min(paint::segment(p, tip, head(0.75)))
                        - stroke
                });
            }
            Self::Reload => {
                // Open circular arc sweeping clockwise with a triangular arrowhead at the end.
                let radius = 0.85 * half;
                let (start, end) = (0.3f32, 1.75 * std::f32::consts::PI);
                let (sin, cos) = end.sin_cos();
                let from_end = |out: f32, on: f32| {
                    point(
                        center.x + (radius + out) * cos - on * sin,
                        center.y + (radius + out) * sin + on * cos,
                    )
                };
                let (inner, outer) = (from_end(-0.8 * radius, 0.0), from_end(0.45 * radius, 0.0));
                let tip = from_end(-0.2 * radius, 0.62 * radius);
                canvas.fill(bounds, color, |p| {
                    (paint::arc(p, center, radius, start, end - start) - stroke)
                        .min(paint::triangle(p, inner, outer, tip))
                });
            }
            Self::Stop => {
                let corner = 0.62;
                canvas.fill(bounds, color, |p| {
                    paint::segment(p, at(-corner, -corner), at(corner, corner)).min(paint::segment(
                        p,
                        at(-corner, corner),
                        at(corner, -corner),
                    )) - stroke
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tgk_core::Rgba8;
    use tgk_term::{Key, MousePosition};

    use super::*;

    const CELL: CellSize = CellSize::new(16, 32);

    fn palette() -> Palette {
        Palette::new(Rgba8::opaque(220, 220, 220), Rgba8::opaque(20, 20, 30))
    }

    fn toolbar() -> ToolbarState {
        ToolbarState::new(Toolbar {
            address: "https://example.com/a/page".to_owned(),
            title: "A page".to_owned(),
            back: true,
            forward: false,
            loading: false,
        })
    }

    fn mouse(kind: MouseKind, x: i32, y: i32) -> MouseEvent {
        MouseEvent {
            kind,
            modifiers: Modifiers::NONE,
            position: MousePosition::Pixel { x, y },
        }
    }

    fn report(
        state: &mut ToolbarState,
        kind: MouseKind,
        x: i32,
        y: i32,
        now: Instant,
    ) -> Option<Answer> {
        let cell = |value: i32, size: u32| u16::try_from(value / i32::try_from(size).unwrap());
        let spot = Spot {
            pixels: (i64::from(x), i64::from(y)),
            cell: cell(x, CELL.width_px)
                .ok()
                .zip(cell(y, CELL.height_px).ok())
                .map(|(col, row)| CellPos::new(col, row)),
            #[expect(clippy::cast_precision_loss, reason = "small test coordinates")]
            col: x as f32 / CELL.width_px as f32,
        };
        state.mouse(&mouse(kind, x, y), spot, 60, 2.0, now)
    }

    #[test]
    fn the_buttons_and_the_field_take_their_cells() {
        assert_eq!(part_at(0, 60), Some(Part::Back));
        assert_eq!(part_at(3, 60), Some(Part::Forward));
        assert_eq!(part_at(5, 60), Some(Part::Reload));
        assert_eq!(part_at(6, 60), Some(Part::Field));
        assert_eq!(part_at(59, 60), Some(Part::Field));
        assert_eq!(part_at(60, 60), None);
        assert_eq!(text_cells(60), Some(7..59));
        // No room for the field.
        assert_eq!(text_cells(8), None);
        assert_eq!(part_at(7, 8), None);
    }

    #[test]
    fn buttons_act_when_released_over_them() {
        let mut state = toolbar();
        let now = Instant::now();
        let left = MouseButton::Left;
        // Pressing and releasing over Back triggers Back.
        assert_eq!(
            report(&mut state, MouseKind::Press(left), 10, 10, now),
            Some(Answer::Nothing)
        );
        assert_eq!(
            report(&mut state, MouseKind::Release(left), 12, 10, now),
            Some(Answer::Toolbar(ToolbarAction::Back))
        );
        // Releasing off the button cancels the click while keeping pointer capture until release.
        report(&mut state, MouseKind::Press(left), 10, 10, now);
        assert_eq!(
            report(&mut state, MouseKind::Move(Some(left)), 10, 200, now),
            Some(Answer::Nothing)
        );
        assert_eq!(
            report(&mut state, MouseKind::Release(left), 10, 200, now),
            Some(Answer::Nothing)
        );
        assert_eq!(
            report(&mut state, MouseKind::Move(None), 10, 200, now),
            None
        );
        // A button release missed outside the window is cleared on the next button-less move.
        report(&mut state, MouseKind::Press(left), 10, 10, now);
        assert_eq!(
            report(&mut state, MouseKind::Move(None), 10, 200, now),
            None
        );
        // Disabled Forward button does nothing.
        report(&mut state, MouseKind::Press(left), 40, 10, now);
        assert_eq!(
            report(&mut state, MouseKind::Release(left), 40, 10, now),
            Some(Answer::Nothing)
        );
        // Reload switches to Stop while loading.
        report(&mut state, MouseKind::Press(left), 70, 10, now);
        assert_eq!(
            report(&mut state, MouseKind::Release(left), 70, 10, now),
            Some(Answer::Toolbar(ToolbarAction::Reload))
        );
        let mut loading = state.toolbar.clone();
        loading.loading = true;
        assert!(state.set(&loading));
        assert!(!state.set(&loading));
        report(&mut state, MouseKind::Press(left), 70, 10, now);
        assert_eq!(
            report(&mut state, MouseKind::Release(left), 70, 10, now),
            Some(Answer::Toolbar(ToolbarAction::Stop))
        );
    }

    #[test]
    fn the_field_takes_the_focus_selects_and_lets_it_go() {
        let mut state = toolbar();
        let now = Instant::now();
        let left = MouseButton::Left;
        // The first press selects the address.
        report(&mut state, MouseKind::Press(left), 200, 10, now);
        report(&mut state, MouseKind::Release(left), 200, 10, now);
        assert!(state.has_focus());
        let editor = state.editor.as_ref().unwrap();
        assert_eq!(
            editor.selected_text().as_deref(),
            Some("https://example.com/a/page")
        );
        // The next, a while later, places the cursor; a drag selects.
        let later = now + Duration::from_secs(1);
        report(
            &mut state,
            MouseKind::Press(left),
            7 * 16 + 4 * 16,
            10,
            later,
        );
        report(
            &mut state,
            MouseKind::Move(Some(left)),
            7 * 16 + 8 * 16,
            10,
            later,
        );
        report(
            &mut state,
            MouseKind::Release(left),
            7 * 16 + 8 * 16,
            10,
            later,
        );
        let editor = state.editor.as_ref().unwrap();
        assert_eq!(editor.selected_text().as_deref(), Some("s://"));
        // Clicking off the toolbar blurs the field and lets the event pass through.
        assert_eq!(
            report(&mut state, MouseKind::Press(left), 200, 300, later),
            None
        );
        assert!(!state.has_focus());
        // Minor pointer jitter during the focusing click preserves select-all; dragging past a
        // character edge switches to a drag selection.
        let again = later + Duration::from_secs(1);
        let (start, wavered, dragged) = (7 * 16 + 4 * 16, 7 * 16 + 4 * 16 + 3, 7 * 16 + 8 * 16);
        report(&mut state, MouseKind::Press(left), start, 10, again);
        report(&mut state, MouseKind::Move(Some(left)), wavered, 10, again);
        let selected = |state: &ToolbarState| state.editor.as_ref().unwrap().selected_text();
        assert_eq!(
            selected(&state).as_deref(),
            Some("https://example.com/a/page")
        );
        report(&mut state, MouseKind::Move(Some(left)), dragged, 10, again);
        assert_eq!(selected(&state).as_deref(), Some("s://"));
        // Explicit `release()` drops pointer capture.
        state.release();
        assert_eq!(
            report(&mut state, MouseKind::Move(None), 10, 300, again),
            None
        );
    }

    #[test]
    fn a_drag_from_the_click_that_focuses_the_field_selects_from_what_was_pressed() {
        // Focusing a long URL keeps the visible prefix aligned so dragging selects the clicked text.
        let mut state = ToolbarState::new(Toolbar {
            address: format!("https://example.com/{}", "x".repeat(100)),
            ..Toolbar::default()
        });
        let palette = palette();
        let shown = |state: &mut ToolbarState| {
            let mut layer = Layer::new(tgk_core::GridSize::new(60, 1));
            state.compose(&mut layer, 60, &palette, false);
            layer.row_text(0)
        };
        let unfocused = shown(&mut state);
        assert_eq!(&unfocused[..34], "       https://example.com/xxxxxxx");
        let (now, left) = (Instant::now(), MouseButton::Left);
        report(&mut state, MouseKind::Press(left), (7 + 10) * 16, 10, now);
        assert!(state.has_focus());
        let focused = shown(&mut state);
        assert_eq!(
            focused[..58],
            unfocused[..58],
            "to the cell the address was cut at"
        );
        report(
            &mut state,
            MouseKind::Move(Some(left)),
            (7 + 14) * 16,
            10,
            now,
        );
        let editor = state.editor.as_ref().unwrap();
        assert_eq!(editor.selected_text().as_deref(), Some("ampl"));
    }

    #[test]
    fn the_fields_cells_are_drawn_again_when_the_pointer_lights_it_or_not() {
        // Releasing a button press over the field (or via `release()`) triggers hover redraw.
        let palette = palette();
        let colors = palette.toolbar;
        let fill = |state: &mut ToolbarState| {
            let mut layer = Layer::new(tgk_core::GridSize::new(60, 1));
            state.compose(&mut layer, 60, &palette, true);
            layer.cell(7, 0).and_then(|cell| cell.style.bg)
        };
        let painted = |state: &mut ToolbarState| {
            state.repaint();
            let frame = state.paint(60, CELL, &palette).expect("painted");
            let [b, g, r, _] = frame.view().span(16, 400, 1).try_into().unwrap();
            Rgba8::opaque(r, g, b)
        };
        let (now, left) = (Instant::now(), MouseButton::Left);
        for let_go in [false, true] {
            let mut state = toolbar();
            assert_eq!(fill(&mut state), Some(colors.field));
            report(&mut state, MouseKind::Press(left), 70, 10, now);
            report(&mut state, MouseKind::Move(Some(left)), 400, 10, now);
            assert!(!state.take_redraw(), "not lit while the button is held");
            assert_eq!(painted(&mut state), colors.field);
            if let_go {
                state.release();
            } else {
                report(&mut state, MouseKind::Release(left), 400, 10, now);
            }
            assert!(state.take_redraw());
            assert_eq!(fill(&mut state), Some(colors.field_hover));
            assert_eq!(painted(&mut state), colors.field_hover);
            assert!(!state.take_redraw());
        }
    }

    #[test]
    fn keys_edit_the_field_and_enter_goes_to_the_address() {
        let mut state = toolbar();
        let typed = |c: char| KeyEvent::press(Key::Char(c), Modifiers::NONE).with_text(c);
        assert_eq!(state.key(&typed('x')), None, "without the focus");
        state.focus();
        for c in "kitty.org".chars() {
            assert_eq!(state.key(&typed(c)), Some(Answer::Nothing));
        }
        // Unhandled shortcuts pass through to the application.
        let reload = KeyEvent::press(Key::Char('r'), Modifiers::SUPER);
        assert_eq!(state.key(&reload), Some(Answer::Passed));
        let enter = KeyEvent::press(Key::Enter, Modifiers::NONE);
        assert_eq!(
            state.key(&enter),
            Some(Answer::Toolbar(ToolbarAction::Go("kitty.org".to_owned())))
        );
        assert!(!state.has_focus());
        // Escape reverts; Ctrl+C copies a selection or reverts if nothing is selected.
        state.focus();
        let ctrl_c = KeyEvent::press(Key::Char('c'), Modifiers::CTRL);
        assert_eq!(
            state.key(&ctrl_c),
            Some(Answer::Copy("https://example.com/a/page".to_owned()))
        );
        state.key(&KeyEvent::press(Key::End, Modifiers::NONE));
        assert_eq!(state.key(&ctrl_c), Some(Answer::Nothing));
        assert!(!state.has_focus());
        // Ctrl-X cuts it.
        state.focus();
        assert_eq!(
            state.key(&KeyEvent::press(Key::Char('x'), Modifiers::CTRL)),
            Some(Answer::Copy("https://example.com/a/page".to_owned()))
        );
        assert_eq!(state.editor.as_ref().unwrap().text(), "");
        state.key(&KeyEvent::press(Key::Escape, Modifiers::NONE));
        state.focus();
        state.key(&typed('x'));
        state.key(&KeyEvent::press(Key::Escape, Modifiers::NONE));
        assert!(!state.has_focus());
        state.focus();
        assert_eq!(
            state.editor.as_ref().unwrap().text(),
            "https://example.com/a/page"
        );
    }

    #[test]
    fn the_field_shows_the_address_its_host_brighter_and_the_title() {
        let palette = palette();
        let mut state = toolbar();
        let mut layer = Layer::new(tgk_core::GridSize::new(60, 1));
        state.compose(&mut layer, 60, &palette, false);
        assert_eq!(
            layer.row_text(0),
            "       https://example.com/a/page                    A page"
        );
        let style = |col: u16| layer.cell(col, 0).map(|cell| cell.style);
        assert_eq!(style(7), Some(palette.toolbar.muted));
        assert_eq!(style(15), Some(palette.toolbar.text));
        assert_eq!(style(26), Some(palette.toolbar.muted));
        assert_eq!(style(58), Some(palette.toolbar.title));
        // Narrower widths truncate the address first, then drop the title altogether.
        let mut layer = Layer::new(tgk_core::GridSize::new(30, 1));
        state.compose(&mut layer, 30, &palette, false);
        assert_eq!(layer.row_text(0), "       https://exam…   A page");
        let mut layer = Layer::new(tgk_core::GridSize::new(20, 1));
        state.compose(&mut layer, 20, &palette, false);
        assert_eq!(layer.row_text(0), "       https://exa…");
        // Focused mode hides the title and shows only the editable address.
        state.focus();
        let mut layer = Layer::new(tgk_core::GridSize::new(60, 1));
        state.compose(&mut layer, 60, &palette, false);
        assert_eq!(layer.row_text(0), "       https://example.com/a/page");
    }

    #[test]
    fn through_placeholder_text_the_fields_cells_take_its_fill_selection_and_cursor() {
        let palette = palette();
        let colors = palette.toolbar;
        let mut state = toolbar();
        let composed = |state: &mut ToolbarState| {
            let mut layer = Layer::new(tgk_core::GridSize::new(40, 1));
            state.compose(&mut layer, 40, &palette, true);
            layer
        };
        let style = |layer: &Layer, col: u16| layer.cell(col, 0).map(|cell| cell.style);
        let fill = |layer: &Layer, col: u16| style(layer, col).and_then(|style| style.bg);
        // Field cells take explicit background fills; button cells stay transparent.
        let layer = composed(&mut state);
        assert_eq!(fill(&layer, 7), Some(colors.field));
        assert_eq!(fill(&layer, 38), Some(colors.field));
        assert_eq!(layer.cell(3, 0), None);
        // Focused mode renders selection and cursor using cell styles.
        state.focus();
        let layer = composed(&mut state);
        let selected = Style::colors(colors.caret, colors.selection);
        assert_eq!(style(&layer, 7), Some(selected));
        state.key(&KeyEvent::press(Key::Home, Modifiers::NONE));
        let layer = composed(&mut state);
        assert_eq!(
            style(&layer, 7),
            Some(Style::colors(colors.field, colors.caret))
        );
        assert_eq!(fill(&layer, 8), Some(colors.field));
    }

    #[test]
    fn the_title_shares_the_field_with_the_address() {
        assert_eq!(share(20, 10, 40), (20, 10));
        assert_eq!(share(20, 0, 40), (20, 0));
        // Long addresses cap the title at 40% (or whatever space remains).
        assert_eq!(share(90, 10, 92), (79, 10));
        assert_eq!(share(90, 50, 92), (53, 36));
        assert_eq!(share(40, 50, 92), (40, 49));
        // Very narrow fields drop the title if it gets fewer than 8 cells.
        assert_eq!(share(30, 20, 18), (18, 0));
        assert_eq!(share(30, 4, 18), (11, 4));
        assert_eq!(share(30, 1, 3), (3, 0));
    }

    #[test]
    fn addresses_split_around_their_hosts() {
        assert_eq!(
            split_address("https://example.com/a?b"),
            Some(("https://", "example.com", "/a?b"))
        );
        assert_eq!(
            split_address("http://localhost:8000/"),
            Some(("http://", "localhost:8000", "/"))
        );
        // Ignore `://` inside path, query, or fragment.
        assert_eq!(
            split_address("https://example.com/r?u=http://evil.com"),
            Some(("https://", "example.com", "/r?u=http://evil.com"))
        );
        assert_eq!(
            split_address("https://en.wikipedia.org/wiki/Help:Contents"),
            Some(("https://", "en.wikipedia.org", "/wiki/Help:Contents"))
        );
        assert_eq!(
            split_address("https://localhost:8000"),
            Some(("https://", "localhost:8000", ""))
        );
        // Exclude userinfo from the highlighted host.
        assert_eq!(
            split_address("https://bank.example@evil.com/login"),
            Some(("https://bank.example@", "evil.com", "/login"))
        );
        assert_eq!(
            split_address("ftp://user:secret@files.example/"),
            Some(("ftp://user:secret@", "files.example", "/"))
        );
        // Reject non-URL schemes and hostless URLs.
        assert_eq!(split_address("javascript:x='a://bank.example'"), None);
        assert_eq!(split_address("data:text/html,a://b"), None);
        assert_eq!(split_address("://example.com"), None);
        assert_eq!(split_address("file:///tmp/a.html"), None);
        assert_eq!(split_address("about:blank"), None);
    }

    #[test]
    fn the_picture_is_painted_again_only_when_it_changes() {
        let palette = palette();
        let mut state = toolbar();
        let frame = state.paint(60, CELL, &palette).expect("painted");
        assert_eq!(frame.size(), PixelSize::new(960, 32));
        assert!(state.paint(60, CELL, &palette).is_none());
        // The background is the terminal's, and the field's fill is lighter.
        let pixel = |frame: &FrameBuffer, x: u32, y: u32| {
            let [b, g, r, _] = frame.view().span(y, x, 1).try_into().unwrap();
            Rgba8::opaque(r, g, b)
        };
        assert_eq!(pixel(&frame, 0, 0), palette.toolbar.background);
        assert_eq!(pixel(&frame, 400, 16), palette.toolbar.field);
        // Hovering over a button paints it again.
        let now = Instant::now();
        report(&mut state, MouseKind::Move(None), 10, 10, now);
        let hovered = state.paint(60, CELL, &palette).expect("painted");
        assert_eq!(pixel(&hovered, 16, 4), palette.toolbar.hover);
        // Clicking the field paints the focus ring; releasing changes nothing visually.
        report(
            &mut state,
            MouseKind::Press(MouseButton::Left),
            400,
            10,
            now,
        );
        assert!(state.paint(60, CELL, &palette).is_some());
        report(
            &mut state,
            MouseKind::Release(MouseButton::Left),
            400,
            10,
            now,
        );
        assert!(state.paint(60, CELL, &palette).is_none());
        state.repaint();
        assert!(state.paint(60, CELL, &palette).is_some());
        // So does a new size.
        assert!(state.paint(40, CELL, &palette).is_some());
    }
}
