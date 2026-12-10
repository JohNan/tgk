//! Decoded terminal mouse events (key and button enums come from `tgk-core`).

use tgk_core::{Modifiers, MouseButton};

/// A decoded terminal mouse event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MouseEvent {
    /// Type of mouse action (press, release, move, or scroll).
    pub kind: MouseKind,
    /// Active modifier keys (`Shift`, `Alt`, `Ctrl`).
    pub modifiers: Modifiers,
    /// Pointer coordinates in cells or device pixels.
    pub position: MousePosition,
}

/// Kind of mouse interaction reported by the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MouseKind {
    /// A mouse button was pressed.
    Press(MouseButton),
    /// A mouse button was released.
    Release(MouseButton),
    /// The pointer moved, optionally while dragging with a button held.
    Move(Option<MouseButton>),
    /// The scroll wheel or trackpad moved one step.
    Scroll(ScrollDirection),
}

/// Scroll direction for [`MouseKind::Scroll`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[expect(missing_docs, reason = "variant names are self-explanatory directions")]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

/// Pointer location in cell coordinates or device pixels (SGR-Pixels, mode 1016).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MousePosition {
    /// Zero-based cell grid coordinates.
    Cell {
        /// Zero-based column.
        col: u16,
        /// Zero-based row.
        row: u16,
    },
    /// Zero-based device pixel offset from the top-left of the grid.
    ///
    /// Coordinates can be negative or exceed the grid when Ghostty reports motion over window
    /// padding.
    Pixel {
        /// Horizontal offset in pixels.
        x: i32,
        /// Vertical offset in pixels.
        y: i32,
    },
}
