//! Surface definitions, display modes, and per-surface options.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tgk_core::{Activity, CellPos, CellRect, GridSize, PixelRect, PointerShape, Renderer};
use tgk_protocol::placeholder;

use crate::metrics::Metrics;
use crate::presenter::Presenter;

/// Controls how a surface is placed and sized inside the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DisplayMode {
    /// Placed inline on the main screen at the current cursor position (`cols` × `rows` cells).
    ///
    /// Scrolls the terminal if needed to make room, leaves the final image in scrollback, and
    /// moves the cursor to the line below the surface when it closes.
    Inline {
        /// Width in columns (clamped to the terminal width).
        cols: u16,
        /// Height in rows (clamped to `terminal_rows - 1`).
        rows: u16,
    },
    /// Occupies the alternate screen, resizing automatically with the terminal window.
    ///
    /// Reserves `chrome_rows` rows at the bottom (for status text or HUD) plus a top row when a
    /// toolbar is active ([`App::set_toolbar`](super::App::set_toolbar)). Cleaned up on exit.
    Fullscreen {
        /// Number of bottom rows reserved for text chrome (e.g. a status bar).
        chrome_rows: u16,
    },
    /// Occupies a caller-managed cell rectangle on whichever screen buffer is active.
    Region(CellRect),
    /// Virtual placement displayed wherever another process prints the surface's Unicode
    /// placeholder text (see [`App::placeholder_text`](super::App::placeholder_text)).
    ///
    /// Because terminal replies do not return to an embedded renderer, frames are paced by an
    /// open-loop byte budget instead of fences.
    Embedded {
        /// Width in columns.
        cols: u16,
        /// Height in rows.
        rows: u16,
    },
}

/// Unique handle identifying a surface registered with an [`App`](super::App).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SurfaceId(pub(crate) u32);

impl fmt::Display for SurfaceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "surface {}", self.0)
    }
}

/// Per-surface presentation and interaction settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct SurfaceOptions {
    /// Whether the surface displays changing content (animation or interaction) rather than a
    /// static image. Dynamic resolution applies to live surfaces by default (`true`).
    pub live: bool,
    /// Z-index stacking order (negative values render underneath terminal text).
    ///
    /// Defaults to `None`, which uses `0` normally or places fullscreen surfaces beneath cell
    /// backgrounds so chrome dialogs and menus render cleanly on top.
    pub z_index: Option<i32>,
    /// Whether the surface accepts pointer, wheel, and keyboard input (default `false`).
    ///
    /// Input is forwarded to the surface's [`Renderer`], or surfaced to the caller as
    /// [`Event::Input`](super::Event::Input) when the surface has no attached renderer.
    pub interactive: bool,
}

impl Default for SurfaceOptions {
    fn default() -> Self {
        Self {
            live: true,
            z_index: None,
            interactive: false,
        }
    }
}

impl SurfaceOptions {
    /// Preset for static, single-frame surfaces (disables dynamic resolution scaling).
    #[must_use]
    pub fn still() -> Self {
        Self {
            live: false,
            ..Self::default()
        }
    }

    /// Sets an explicit `z_index` stacking order.
    #[must_use]
    pub fn z_index(mut self, z_index: i32) -> Self {
        self.z_index = Some(z_index);
        self
    }

    /// Places the surface beneath terminal text and cell backgrounds (the default for fullscreen
    /// surfaces).
    ///
    /// [`TextLayer`](crate::TextLayer) text renders on top, and cells with an explicit background
    /// color cover the surface.
    #[must_use]
    pub fn behind_text(self) -> Self {
        self.z_index(super::BEHIND_TEXT)
    }

    /// Enables or disables mouse and keyboard input routing for this surface.
    #[must_use]
    pub fn interactive(mut self, interactive: bool) -> Self {
        self.interactive = interactive;
        self
    }
}

pub(crate) struct Surface {
    pub(crate) id: SurfaceId,
    pub(crate) mode: DisplayMode,
    pub(crate) options: SurfaceOptions,
    pub(crate) presenter: Presenter,
    pub(crate) renderer: Option<Box<dyn Renderer>>,
    pub(crate) metrics: Metrics,
    pub(crate) alternate: bool,
    pub(crate) ended: bool,
    /// Set while stopping the renderer so it gives up waiting on a full event channel.
    pub(crate) stopping: Arc<AtomicBool>,
    pub(crate) stocked: usize,
    pub(crate) activity: Option<Activity>,
    pub(crate) pointer_shape: PointerShape,
    /// Incremented whenever the surface's renderer is replaced so stale events are ignored.
    pub(crate) renderer_generation: u32,
    pub(crate) selections_asked: u32,
    /// Image ID currently referenced by placeholder text printed over this surface's cells.
    pub(crate) named: Option<tgk_protocol::kitty::ImageId>,
    /// Whether an [`Event::Redraw`](super::Event::Redraw) is pending for this surface.
    pub(crate) redraw: bool,
    /// Cadence slot of the last [`Event::Redraw`](super::Event::Redraw) queued.
    pub(crate) last_redraw: Option<std::time::Instant>,
    /// When the pending frame was submitted, if earlier chrome and text-layer updates are waiting
    /// to land with it (for at most `CHROME_WAIT`).
    pub(crate) carries_chrome: Option<std::time::Instant>,
}

impl Surface {
    pub(crate) fn stop_renderer(&mut self) {
        self.stopping.store(true, Ordering::Relaxed);
        if let Some(renderer) = self.renderer.as_mut() {
            let _ = renderer.stop();
        }
    }

    pub(crate) fn takes_input(&self) -> bool {
        self.options.interactive
            && !self.ended
            && !matches!(self.mode, DisplayMode::Embedded { .. })
    }

    pub(crate) fn pixel_rect(&self) -> PixelRect {
        let geometry = self.presenter.geometry();
        geometry.rect().to_pixels(geometry.cell)
    }

    pub(crate) fn placeholder_writer(&self) -> Option<placeholder::Writer> {
        let cells = self.presenter.geometry().cells;
        placeholder::Writer::new(self.presenter.image_id(), cells.cols, cells.rows)
    }
}

impl fmt::Debug for Surface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Surface")
            .field("id", &self.id)
            .field("named", &self.named)
            .field("mode", &self.mode)
            .field("options", &self.options)
            .field("presenter", &self.presenter)
            .field("renderer", &self.renderer.is_some())
            .field("metrics", &self.metrics)
            .field("alternate", &self.alternate)
            .field("ended", &self.ended)
            .field("stopping", &self.stopping)
            .field("stocked", &self.stocked)
            .field("activity", &self.activity)
            .field("pointer_shape", &self.pointer_shape)
            .field("renderer_generation", &self.renderer_generation)
            .field("selections_asked", &self.selections_asked)
            .field("redraw", &self.redraw)
            .field("last_redraw", &self.last_redraw)
            .field("carries_chrome", &self.carries_chrome)
            .finish()
    }
}

/// Computes the cell rectangle for `mode` on `grid` (anchored at `anchor` for inline surfaces,
/// or below `top` toolbar rows for fullscreen surfaces). Returns `None` if zero cells fit.
pub(crate) fn cells(mode: DisplayMode, grid: GridSize, anchor: u16, top: u16) -> Option<CellRect> {
    let rect = match mode {
        DisplayMode::Inline { cols, rows } => CellRect::new(
            CellPos::new(0, anchor),
            GridSize::new(cols.min(grid.cols), rows.min(grid.rows.saturating_sub(1))),
        ),
        DisplayMode::Fullscreen { chrome_rows } => {
            let top = top.min(grid.rows);
            CellRect::new(
                CellPos::new(0, top),
                GridSize::new(grid.cols, (grid.rows - top).saturating_sub(chrome_rows)),
            )
        }
        DisplayMode::Region(rect) => {
            let col = rect.col.min(grid.cols);
            let row = rect.row.min(grid.rows);
            CellRect::new(
                CellPos::new(col, row),
                GridSize::new(
                    rect.cols.min(grid.cols - col),
                    rect.rows.min(grid.rows - row),
                ),
            )
        }
        // Embedded surfaces live in text flow; cap rows to the placeholder diacritic limit (297).
        DisplayMode::Embedded { cols, rows } => CellRect::new(
            CellPos::new(0, 0),
            GridSize::new(cols, rows.min(placeholder::MAX_DIACRITIC_VALUE + 1)),
        ),
    };
    (!rect.is_empty()).then_some(rect)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_place_surfaces_on_the_grid() {
        let grid = GridSize::new(80, 24);
        assert_eq!(
            cells(
                DisplayMode::Inline {
                    cols: 100,
                    rows: 30
                },
                grid,
                3,
                0
            ),
            Some(CellRect::new(CellPos::new(0, 3), GridSize::new(80, 23)))
        );
        assert_eq!(
            cells(DisplayMode::Fullscreen { chrome_rows: 1 }, grid, 0, 0),
            Some(CellRect::new(CellPos::new(0, 0), GridSize::new(80, 23)))
        );
        // Below the toolbar.
        assert_eq!(
            cells(DisplayMode::Fullscreen { chrome_rows: 0 }, grid, 0, 1),
            Some(CellRect::new(CellPos::new(0, 1), GridSize::new(80, 23)))
        );
        assert_eq!(
            cells(
                DisplayMode::Fullscreen { chrome_rows: 1 },
                GridSize::new(80, 2),
                0,
                1
            ),
            None
        );
        let region = CellRect::new(CellPos::new(70, 20), GridSize::new(20, 20));
        assert_eq!(
            cells(DisplayMode::Region(region), grid, 0, 0),
            Some(CellRect::new(CellPos::new(70, 20), GridSize::new(10, 4)))
        );
        let outside = CellRect::new(CellPos::new(90, 0), GridSize::new(5, 5));
        assert_eq!(cells(DisplayMode::Region(outside), grid, 0, 0), None);
        // Embedded surfaces aren't clipped to the terminal grid, only to the 297-row diacritic cap.
        assert_eq!(
            cells(DisplayMode::Embedded { cols: 4, rows: 2 }, grid, 0, 0),
            Some(CellRect::new(CellPos::new(0, 0), GridSize::new(4, 2)))
        );
        assert_eq!(
            cells(DisplayMode::Embedded { cols: 4, rows: 900 }, grid, 7, 0),
            Some(CellRect::new(CellPos::new(0, 0), GridSize::new(4, 297)))
        );
        assert_eq!(
            cells(DisplayMode::Embedded { cols: 0, rows: 2 }, grid, 0, 0),
            None
        );
        assert_eq!(
            cells(DisplayMode::Fullscreen { chrome_rows: 30 }, grid, 0, 0),
            None
        );
    }

    #[test]
    fn options_default_to_live() {
        assert!(SurfaceOptions::default().live);
        assert!(!SurfaceOptions::default().interactive);
        let still = SurfaceOptions::still().z_index(-1);
        assert!(!still.live);
        assert_eq!(still.z_index, Some(-1));
        assert!(SurfaceOptions::default().interactive(true).interactive);
        assert_eq!(SurfaceId(3).to_string(), "surface 3");
    }
}
