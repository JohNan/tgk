//! Pixel and terminal-cell geometry types.
//!
//! Terminals work with two coordinate systems: *device pixels* (used by frames, surfaces, and
//! SGR-Pixels mouse reports) and *cells* (the terminal character grid). Every surface spans an
//! integer number of cells, with its pixel dimensions equal to its cell count multiplied by
//! [`CellSize`], keeping frames mapped 1:1 to device pixels.
//!
//! Pixel coordinates use `u32` and cell coordinates use `u16` (matching terminal protocol limits).
//! Out-of-range arithmetic saturates rather than wrapping or panicking.

use std::fmt;

/// A position in device pixels relative to the top-left corner of a frame or surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PixelPoint {
    /// Horizontal offset from the left edge, in pixels.
    pub x: u32,
    /// Vertical offset from the top edge, in pixels.
    pub y: u32,
}

impl PixelPoint {
    /// The top-left origin `(0, 0)`.
    pub const ORIGIN: Self = Self { x: 0, y: 0 };

    /// Creates a point at `(x, y)` pixels.
    #[must_use]
    pub const fn new(x: u32, y: u32) -> Self {
        Self { x, y }
    }
}

/// Dimensions in device pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PixelSize {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl PixelSize {
    /// Creates a pixel size of `width` × `height`.
    #[must_use]
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    /// Total number of pixels (`width * height`).
    #[must_use]
    pub const fn area(self) -> u64 {
        self.width as u64 * self.height as u64
    }

    /// Returns `true` if either dimension is zero.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }
}

impl fmt::Display for PixelSize {
    /// Formats as `WIDTH×HEIGHT` (for example, `1600×1000`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}×{}", self.width, self.height)
    }
}

/// A rectangle in device pixels covering columns `x..x + width` and rows `y..y + height`.
///
/// A rectangle with zero width or height is empty. Right and bottom edges saturate at `u32::MAX`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PixelRect {
    /// Left edge in pixels.
    pub x: u32,
    /// Top edge in pixels.
    pub y: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl PixelRect {
    /// Creates a rectangle with top-left corner `(x, y)` and the given dimensions.
    #[must_use]
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Creates a rectangle of `size` anchored at `(0, 0)`.
    #[must_use]
    pub const fn from_size(size: PixelSize) -> Self {
        Self::new(0, 0, size.width, size.height)
    }

    /// Creates a rectangle from half-open edges `left..right` and `top..bottom`.
    ///
    /// Returns `None` if `left > right` or `top > bottom`.
    #[must_use]
    pub const fn from_edges(left: u32, top: u32, right: u32, bottom: u32) -> Option<Self> {
        if left > right || top > bottom {
            return None;
        }
        Some(Self::new(left, top, right - left, bottom - top))
    }

    /// Top-left corner of the rectangle.
    #[must_use]
    pub const fn origin(self) -> PixelPoint {
        PixelPoint::new(self.x, self.y)
    }

    /// Dimensions of the rectangle.
    #[must_use]
    pub const fn size(self) -> PixelSize {
        PixelSize::new(self.width, self.height)
    }

    /// Exclusive right edge (`x + width`, saturating at `u32::MAX`).
    #[must_use]
    pub const fn right(self) -> u32 {
        self.x.saturating_add(self.width)
    }

    /// Exclusive bottom edge (`y + height`, saturating at `u32::MAX`).
    #[must_use]
    pub const fn bottom(self) -> u32 {
        self.y.saturating_add(self.height)
    }

    /// Returns `true` if the rectangle covers zero pixels.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.right() == self.x || self.bottom() == self.y
    }

    /// Total number of pixels inside the rectangle.
    #[must_use]
    pub const fn area(self) -> u64 {
        (self.right() - self.x) as u64 * (self.bottom() - self.y) as u64
    }

    /// Returns `true` if `point` lies within the rectangle.
    #[must_use]
    pub const fn contains(self, point: PixelPoint) -> bool {
        point.x >= self.x && point.x < self.right() && point.y >= self.y && point.y < self.bottom()
    }

    /// Returns `true` if all of `other` lies within the rectangle.
    ///
    /// ```
    /// use tgk_core::PixelRect;
    ///
    /// let rect = PixelRect::new(10, 10, 20, 20);
    /// assert!(rect.covers(PixelRect::new(10, 15, 20, 5)));
    /// assert!(!rect.covers(PixelRect::new(25, 15, 10, 5)));
    /// ```
    #[must_use]
    pub const fn covers(self, other: Self) -> bool {
        self.x <= other.x
            && self.y <= other.y
            && self.right() >= other.right()
            && self.bottom() >= other.bottom()
    }

    /// Returns the overlapping region of two rectangles, or `None` if they do not intersect.
    #[must_use]
    pub fn intersection(self, other: Self) -> Option<Self> {
        let left = self.x.max(other.x);
        let top = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        (left < right && top < bottom).then(|| Self::new(left, top, right - left, bottom - top))
    }

    /// Returns `true` if the two rectangles overlap by at least one pixel.
    #[must_use]
    pub fn intersects(self, other: Self) -> bool {
        self.intersection(other).is_some()
    }

    /// Returns the smallest rectangle containing both `self` and `other`.
    ///
    /// Empty rectangles are ignored.
    #[must_use]
    pub fn bounding_union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        let left = self.x.min(other.x);
        let top = self.y.min(other.y);
        let right = self.right().max(other.right());
        let bottom = self.bottom().max(other.bottom());
        Self::new(left, top, right - left, bottom - top)
    }
}

impl fmt::Display for PixelRect {
    /// Formats in X11 geometry notation (`WIDTH×HEIGHT+X+Y`, e.g. `200×100+40+8`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}×{}+{}+{}", self.width, self.height, self.x, self.y)
    }
}

/// Dimensions of a single terminal character cell in device pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CellSize {
    /// Cell width in device pixels.
    pub width_px: u32,
    /// Cell height in device pixels.
    pub height_px: u32,
}

impl CellSize {
    /// Creates a cell size of `width_px` × `height_px` device pixels.
    #[must_use]
    pub const fn new(width_px: u32, height_px: u32) -> Self {
        Self {
            width_px,
            height_px,
        }
    }

    /// Converts the cell dimensions to a [`PixelSize`].
    #[must_use]
    pub const fn as_pixels(self) -> PixelSize {
        PixelSize::new(self.width_px, self.height_px)
    }

    /// Estimates the display's device pixel ratio from cell height.
    ///
    /// Returns `2.0` for cells at least 23 device pixels tall (typical of high-DPI displays at
    /// default font sizes) and `1.0` otherwise.
    #[must_use]
    pub fn device_pixel_ratio(self) -> f32 {
        if self.height_px >= 23 { 2.0 } else { 1.0 }
    }
}

impl fmt::Display for CellSize {
    /// Formats as `WIDTH×HEIGHT px` (for example, `16×34 px`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}×{} px", self.width_px, self.height_px)
    }
}

/// Dimensions of a terminal grid in columns and rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct GridSize {
    /// Number of columns.
    pub cols: u16,
    /// Number of rows.
    pub rows: u16,
}

impl GridSize {
    /// Creates a grid size of `cols` columns by `rows` rows.
    #[must_use]
    pub const fn new(cols: u16, rows: u16) -> Self {
        Self { cols, rows }
    }

    /// Returns `true` if either `cols` or `rows` is zero.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.cols == 0 || self.rows == 0
    }

    /// Converts this grid size to device pixels given `cell` dimensions.
    #[must_use]
    pub const fn to_pixels(self, cell: CellSize) -> PixelSize {
        PixelSize::new(
            (self.cols as u32).saturating_mul(cell.width_px),
            (self.rows as u32).saturating_mul(cell.height_px),
        )
    }
}

impl fmt::Display for GridSize {
    /// Formats as `COLS×ROWS` (for example, `200×56`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}×{}", self.cols, self.rows)
    }
}

/// A zero-based cell coordinate on the terminal grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct CellPos {
    /// Zero-based column index.
    pub col: u16,
    /// Zero-based row index.
    pub row: u16,
}

impl CellPos {
    /// Creates a cell position at zero-based `(col, row)`.
    #[must_use]
    pub const fn new(col: u16, row: u16) -> Self {
        Self { col, row }
    }

    /// Returns the device-pixel position of this cell's top-left corner.
    #[must_use]
    pub const fn to_pixels(self, cell: CellSize) -> PixelPoint {
        PixelPoint::new(
            (self.col as u32).saturating_mul(cell.width_px),
            (self.row as u32).saturating_mul(cell.height_px),
        )
    }
}

/// A rectangle on the terminal grid covering columns `col..col + cols` and rows `row..row + rows`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct CellRect {
    /// Leftmost column (zero-based).
    pub col: u16,
    /// Topmost row (zero-based).
    pub row: u16,
    /// Width in columns.
    pub cols: u16,
    /// Height in rows.
    pub rows: u16,
}

impl CellRect {
    /// Creates a cell rectangle anchored at `pos` with dimensions `size`.
    #[must_use]
    pub const fn new(pos: CellPos, size: GridSize) -> Self {
        Self {
            col: pos.col,
            row: pos.row,
            cols: size.cols,
            rows: size.rows,
        }
    }

    /// Top-left cell position.
    #[must_use]
    pub const fn pos(self) -> CellPos {
        CellPos::new(self.col, self.row)
    }

    /// Grid dimensions of the rectangle.
    #[must_use]
    pub const fn size(self) -> GridSize {
        GridSize::new(self.cols, self.rows)
    }

    /// Exclusive right column (`col + cols`), returned as `u32` to avoid `u16` overflow.
    #[must_use]
    pub const fn end_col(self) -> u32 {
        self.col as u32 + self.cols as u32
    }

    /// Exclusive bottom row (`row + rows`), returned as `u32` to avoid `u16` overflow.
    #[must_use]
    pub const fn end_row(self) -> u32 {
        self.row as u32 + self.rows as u32
    }

    /// Returns `true` if the rectangle covers zero cells.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.cols == 0 || self.rows == 0
    }

    /// Returns `true` if `pos` lies inside the rectangle.
    #[must_use]
    pub const fn contains(self, pos: CellPos) -> bool {
        pos.col >= self.col
            && (pos.col as u32) < self.end_col()
            && pos.row >= self.row
            && (pos.row as u32) < self.end_row()
    }

    /// Converts this cell rectangle to device pixels given `cell` dimensions.
    #[must_use]
    pub const fn to_pixels(self, cell: CellSize) -> PixelRect {
        let origin = self.pos().to_pixels(cell);
        let size = self.size().to_pixels(cell);
        PixelRect::new(origin.x, origin.y, size.width, size.height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_edges_and_area() {
        let rect = PixelRect::new(10, 20, 30, 40);
        assert_eq!((rect.right(), rect.bottom()), (40, 60));
        assert_eq!(rect.area(), 1200);
        assert_eq!(rect.origin(), PixelPoint::new(10, 20));
        assert_eq!(rect.size(), PixelSize::new(30, 40));
        assert!(!rect.is_empty());
        assert!(PixelRect::new(5, 5, 0, 9).is_empty());
        assert!(PixelRect::new(5, 5, 9, 0).is_empty());
        assert_eq!(PixelRect::from_edges(10, 20, 40, 60), Some(rect));
        assert_eq!(PixelRect::from_edges(41, 20, 40, 60), None);
        assert_eq!(
            PixelRect::from_size(PixelSize::new(4, 3)),
            PixelRect::new(0, 0, 4, 3)
        );
    }

    #[test]
    fn rect_edges_saturate() {
        let rect = PixelRect::new(u32::MAX - 5, u32::MAX - 1, 100, 100);
        assert_eq!((rect.right(), rect.bottom()), (u32::MAX, u32::MAX));
        assert_eq!(rect.area(), 5);
        let tall = PixelRect::new(0, 0, u32::MAX, u32::MAX);
        assert_eq!(tall.area(), u64::from(u32::MAX) * u64::from(u32::MAX));
    }

    #[test]
    fn rect_contains_its_pixels_only() {
        let rect = PixelRect::new(2, 3, 4, 5);
        assert!(rect.contains(PixelPoint::new(2, 3)));
        assert!(rect.contains(PixelPoint::new(5, 7)));
        assert!(!rect.contains(PixelPoint::new(6, 7)));
        assert!(!rect.contains(PixelPoint::new(5, 8)));
        assert!(!rect.contains(PixelPoint::new(1, 3)));
        assert!(!PixelRect::new(2, 3, 0, 5).contains(PixelPoint::new(2, 3)));
    }

    #[test]
    fn rect_intersection_and_bounding_union() {
        let a = PixelRect::new(0, 0, 10, 10);
        let b = PixelRect::new(5, 8, 10, 10);
        assert_eq!(a.intersection(b), Some(PixelRect::new(5, 8, 5, 2)));
        assert!(a.intersects(b));
        // Touching rectangles share no pixel.
        let c = PixelRect::new(10, 0, 5, 5);
        assert_eq!(a.intersection(c), None);
        assert!(!a.intersects(c));
        assert_eq!(a.bounding_union(b), PixelRect::new(0, 0, 15, 18));
        let empty = PixelRect::new(100, 100, 0, 0);
        assert_eq!(a.bounding_union(empty), a);
        assert_eq!(empty.bounding_union(a), a);
    }

    #[test]
    fn cells_to_pixels() {
        let cell = CellSize::new(16, 34);
        assert_eq!(
            GridSize::new(100, 30).to_pixels(cell),
            PixelSize::new(1600, 1020)
        );
        assert_eq!(CellPos::new(3, 2).to_pixels(cell), PixelPoint::new(48, 68));
        let rect = CellRect::new(CellPos::new(3, 2), GridSize::new(10, 4));
        assert_eq!(rect.to_pixels(cell), PixelRect::new(48, 68, 160, 136));
        assert_eq!((rect.end_col(), rect.end_row()), (13, 6));
        assert_eq!(cell.as_pixels(), PixelSize::new(16, 34));
    }

    #[test]
    fn cell_conversions_saturate() {
        let huge = CellSize::new(u32::MAX, u32::MAX);
        assert_eq!(
            GridSize::new(2, 3).to_pixels(huge),
            PixelSize::new(u32::MAX, u32::MAX)
        );
        let rect = CellRect::new(CellPos::new(u16::MAX, u16::MAX), GridSize::new(u16::MAX, 1));
        assert_eq!(rect.end_col(), 2 * u32::from(u16::MAX));
    }

    #[test]
    fn cell_rect_contains() {
        let rect = CellRect::new(CellPos::new(1, 1), GridSize::new(2, 3));
        assert!(rect.contains(CellPos::new(1, 1)));
        assert!(rect.contains(CellPos::new(2, 3)));
        assert!(!rect.contains(CellPos::new(3, 3)));
        assert!(!rect.contains(CellPos::new(2, 4)));
        assert!(!rect.contains(CellPos::new(0, 1)));
        assert!(CellRect::new(CellPos::new(1, 1), GridSize::new(0, 3)).is_empty());
        // The far edge may lie past u16::MAX without wrapping.
        let edge = CellRect::new(CellPos::new(u16::MAX, 0), GridSize::new(1, 1));
        assert!(edge.contains(CellPos::new(u16::MAX, 0)));
    }

    #[test]
    fn display() {
        assert_eq!(PixelSize::new(1600, 1000).to_string(), "1600×1000");
        assert_eq!(PixelRect::new(40, 8, 200, 100).to_string(), "200×100+40+8");
        assert_eq!(CellSize::new(16, 34).to_string(), "16×34 px");
        assert_eq!(GridSize::new(200, 56).to_string(), "200×56");
    }
}
