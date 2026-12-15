//! Full-resolution shadow buffer and block-level damage refinement.
//!
//! Each presenter keeps a *shadow* copy of the surface at native resolution in straight-alpha
//! RGBA8. Because renderer damage hints can be coarse (for example, Ladybird reports 512-pixel
//! bands), the shadow refines incoming frames row-by-row against the previous contents in
//! blocks of at most 64×64 pixels, copying only blocks that actually changed and optionally
//! tracking each block's tight changed bounds.
//!
//! Blocks subdivide the tile grid so no block crosses a tile boundary, giving exact per-tile
//! dirty tracking.
//!
//! A shadow can also retain the previous frame's pixels so scrolled content can be detected and
//! reused.

use std::ops::Range;

use tgk_core::kernel::{self, DisplayP3};
use tgk_core::parallel;
use tgk_core::{FrameView, PixelRect, PixelSize};

/// Maximum width and height of a damage-comparison block in pixels.
const BLOCK: u32 = 64;

#[derive(Debug, Clone, Default)]
pub(crate) struct BitSet {
    words: Vec<u64>,
}

impl BitSet {
    pub(crate) fn with_len(len: usize) -> Self {
        Self {
            words: vec![0; len.div_ceil(64)],
        }
    }

    pub(crate) fn insert(&mut self, index: usize) {
        self.words[index / 64] |= 1 << (index % 64);
    }

    pub(crate) fn contains(&self, index: usize) -> bool {
        self.words[index / 64] & (1 << (index % 64)) != 0
    }

    pub(crate) fn clear(&mut self) {
        self.words.fill(0);
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.words.iter().all(|&word| word == 0)
    }

    /// Yields contiguous runs of set columns in `row` of a grid `width` columns wide.
    fn runs(&self, row: usize, width: usize) -> impl Iterator<Item = Range<usize>> + '_ {
        let contains = move |column: &usize| self.contains(row * width + column);
        let mut column = 0;
        std::iter::from_fn(move || {
            let start = (column..width).find(contains)?;
            let end = (start..width).find(|column| !contains(column));
            column = end.unwrap_or(width);
            Some(start..column)
        })
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.words.iter().enumerate().flat_map(|(index, &word)| {
            let mut bits = word;
            std::iter::from_fn(move || {
                (bits != 0).then(|| {
                    let bit = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    index * 64 + bit
                })
            })
        })
    }
}

/// Partition of a surface into tiles and their sub-blocks (no block crosses a tile boundary).
#[derive(Debug, Clone, Default)]
pub(crate) struct Grid {
    size: PixelSize,
    tile_x: Vec<u32>,
    tile_y: Vec<u32>,
    block_x: Vec<u32>,
    block_y: Vec<u32>,
    block_tile_x: Vec<usize>,
    block_tile_y: Vec<usize>,
}

impl Grid {
    pub(crate) fn new(size: PixelSize, tile: PixelSize) -> Self {
        let edges = |length: u32, step: u32| -> Vec<u32> {
            let mut edges: Vec<u32> = (0..length).step_by(step.max(1) as usize).collect();
            edges.push(length);
            edges
        };
        let tile_x = edges(size.width, tile.width);
        let tile_y = edges(size.height, tile.height);
        let blocks = |tiles: &[u32]| {
            let mut edges = vec![0];
            let mut owners = Vec::new();
            for (index, pair) in tiles.windows(2).enumerate() {
                let mut edge = pair[0];
                while edge < pair[1] {
                    edge = (edge + BLOCK).min(pair[1]);
                    edges.push(edge);
                    owners.push(index);
                }
            }
            (edges, owners)
        };
        let (block_x, block_tile_x) = blocks(&tile_x);
        let (block_y, block_tile_y) = blocks(&tile_y);
        Self {
            size,
            tile_x,
            tile_y,
            block_x,
            block_y,
            block_tile_x,
            block_tile_y,
        }
    }

    pub(crate) fn block_columns(&self) -> usize {
        self.block_x.len().saturating_sub(1)
    }

    pub(crate) fn block_rows(&self) -> usize {
        self.block_y.len().saturating_sub(1)
    }

    pub(crate) fn block_count(&self) -> usize {
        self.block_columns() * self.block_rows()
    }

    /// Iterates over all blocks, or a checkerboard subset when `alternate` is `true` (used to
    /// pre-size scratch regions for worst-case fragmented damage).
    pub(crate) fn blocks(&self, alternate: bool) -> impl Iterator<Item = PixelRect> + '_ {
        (0..self.block_rows()).flat_map(move |row| {
            (0..self.block_columns())
                .filter(move |column| !alternate || (row + column) % 2 == 0)
                .map(move |column| self.block(column, row))
        })
    }

    pub(crate) fn tile_columns(&self) -> usize {
        self.tile_x.len().saturating_sub(1)
    }

    pub(crate) fn tile_count(&self) -> usize {
        self.tile_columns() * self.tile_y.len().saturating_sub(1)
    }

    pub(crate) fn tile(&self, index: usize) -> PixelRect {
        let (row, column) = (index / self.tile_columns(), index % self.tile_columns());
        span_rect(&self.tile_x, &self.tile_y, column, row)
    }

    /// Returns the block at `(column, row)`, whose linear index is `row * block_columns + column`.
    pub(crate) fn block(&self, column: usize, row: usize) -> PixelRect {
        span_rect(&self.block_x, &self.block_y, column, row)
    }

    pub(crate) fn block_at(&self, index: usize) -> PixelRect {
        let columns = self.block_columns();
        self.block(index % columns, index / columns)
    }

    /// Yields the linear indices of all blocks intersecting `rect`.
    pub(crate) fn block_indices(&self, rect: PixelRect) -> impl Iterator<Item = usize> + use<> {
        let (columns, rows) = self.blocks_touching(rect);
        let width = self.block_columns();
        rows.flat_map(move |row| columns.clone().map(move |column| row * width + column))
    }

    fn block_tile(&self, column: usize, row: usize) -> usize {
        self.block_tile_y[row] * self.tile_columns() + self.block_tile_x[column]
    }

    fn blocks_touching(&self, rect: PixelRect) -> (Range<usize>, Range<usize>) {
        let span = |edges: &[u32], start: u32, end: u32| {
            let first = edges[1..].partition_point(|&edge| edge <= start);
            let last = edges[..edges.len() - 1].partition_point(|&edge| edge < end);
            first..last.max(first)
        };
        (
            span(&self.block_x, rect.x, rect.right()),
            span(&self.block_y, rect.y, rect.bottom()),
        )
    }
}

fn span_rect(xs: &[u32], ys: &[u32], column: usize, row: usize) -> PixelRect {
    PixelRect::new(
        xs[column],
        ys[row],
        xs[column + 1] - xs[column],
        ys[row + 1] - ys[row],
    )
}

/// Full-resolution shadow buffer tracking dirty blocks, dirty tiles, and opacity.
#[derive(Debug, Clone, Default)]
pub(crate) struct Shadow {
    grid: Grid,
    /// Tightly packed straight-alpha RGBA8 pixels.
    pixels: Vec<u8>,
    /// Pixels from before the last refinement, or empty when history tracking is disabled.
    history: Vec<u8>,
    /// Blocks where `history` lags behind `pixels`.
    outdated: BitSet,
    /// Blocks touched by renderer damage since the last refinement.
    candidate: BitSet,
    /// Blocks whose pixels actually changed during the last refinement.
    dirty: BitSet,
    /// Tight bounding box of changed pixels within each dirty block (when `bounding` is enabled).
    extents: Vec<PixelRect>,
    bounding: bool,
    dirty_area: u64,
    dirty_tiles: BitSet,
    /// Count of non-opaque pixels (`alpha != 255`) currently in `pixels`.
    translucent: u64,
    bands: Vec<Band>,
    colors: Option<&'static DisplayP3>,
}

/// Minimum candidate pixels per worker thread (~512K pixels, roughly >=1 ms of work).
const BAND_PIXELS: u64 = 1 << 19;

#[derive(Debug, Clone, Default)]
struct Band {
    scratch: Vec<u8>,
    /// Changed-pixel bounding box for each block in the current block row.
    extents: Vec<PixelRect>,
    dirty: Vec<(usize, PixelRect)>,
    gained: u64,
    lost: u64,
}

#[derive(Clone, Copy)]
struct Refining<'a> {
    grid: &'a Grid,
    candidate: &'a BitSet,
    colors: Option<&'static DisplayP3>,
    frame: FrameView<'a>,
    counting: bool,
    bounding: bool,
    outdated: &'a BitSet,
}

impl Shadow {
    pub(crate) fn new(
        size: PixelSize,
        tile: PixelSize,
        colors: Option<&'static DisplayP3>,
    ) -> Self {
        let grid = Grid::new(size, tile);
        let blocks = grid.block_count();
        let tiles = grid.tile_count();
        let mut shadow = Self {
            pixels: vec![0; usize::try_from(size.area() * 4).expect("surface fits in memory")],
            history: Vec::new(),
            outdated: BitSet::with_len(blocks),
            candidate: BitSet::with_len(blocks),
            dirty: BitSet::with_len(blocks),
            extents: vec![PixelRect::default(); blocks],
            bounding: false,
            dirty_area: 0,
            dirty_tiles: BitSet::with_len(tiles),
            translucent: size.area(),
            bands: Vec::new(),
            colors,
            grid,
        };
        shadow.mark_all();
        shadow
    }

    pub(crate) fn grid(&self) -> &Grid {
        &self.grid
    }

    pub(crate) fn size(&self) -> PixelSize {
        self.grid.size
    }

    pub(crate) fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// Enables per-block tight bounding boxes for [changed pixels](Self::changes).
    pub(crate) fn bound_changes(&mut self) {
        self.bounding = true;
    }

    /// Begins retaining the previous frame's pixels across refinements.
    pub(crate) fn keep_history(&mut self) {
        self.history.clone_from(&self.pixels);
        self.outdated.clear();
    }

    /// Previous frame's pixels from before the last refinement, if
    /// [history is enabled](Self::keep_history).
    pub(crate) fn history(&self) -> Option<&[u8]> {
        (!self.history.is_empty()).then_some(&self.history)
    }

    /// Bitset of blocks whose pixels changed in the last refinement.
    pub(crate) fn dirty(&self) -> &BitSet {
        &self.dirty
    }

    pub(crate) fn is_opaque(&self) -> bool {
        self.translucent == 0
    }

    pub(crate) fn mark(&mut self, rect: PixelRect) {
        let Some(rect) = rect.intersection(PixelRect::from_size(self.grid.size)) else {
            return;
        };
        for index in self.grid.block_indices(rect) {
            self.candidate.insert(index);
        }
    }

    pub(crate) fn mark_all(&mut self) {
        self.mark(PixelRect::from_size(self.grid.size));
    }

    #[cfg(test)]
    pub(crate) fn has_candidates(&self) -> bool {
        !self.candidate.is_empty()
    }

    /// Compares all candidate blocks against `frame`, copies changed blocks into the shadow, and
    /// updates dirty block/tile bitsets. Splits large refinements across worker threads.
    pub(crate) fn refine(&mut self, frame: FrameView<'_>) {
        // Sync blocks that changed last time into `history` before overwriting them.
        std::mem::swap(&mut self.dirty, &mut self.outdated);
        self.dirty.clear();
        self.dirty_tiles.clear();
        self.dirty_area = 0;
        let block_rows = self.grid.block_rows();
        let width = self.grid.block_columns();
        if block_rows == 0 || width == 0 {
            self.candidate.clear();
            return;
        }
        let grid = &self.grid;
        let blocks = || {
            let blocks = self.candidate.iter();
            blocks.map(|index| (index / width, grid.block_at(index).area()))
        };
        let candidates: u64 = blocks().map(|(_, pixels)| pixels).sum();
        let count = parallel::share(candidates, BAND_PIXELS).min(block_rows);
        let cuts = cut_bands(blocks(), candidates, count, block_rows);
        while self.bands.len() < count {
            self.bands.push(Band::default());
        }
        let refining = Refining {
            grid: &self.grid,
            candidate: &self.candidate,
            colors: self.colors,
            frame,
            counting: self.translucent > 0,
            bounding: self.bounding,
            outdated: &self.outdated,
        };
        let stride = self.grid.size.width as usize * 4;
        let mut pixels = self.pixels.as_mut_slice();
        let mut history = self.history.as_mut_slice();
        let work = self.bands[..count]
            .iter_mut()
            .zip(cuts[..=count].windows(2))
            .filter_map(|(memory, cut)| {
                let rows = cut[0]..cut[1];
                let height = refining.grid.block_y[rows.end] - refining.grid.block_y[rows.start];
                let taken = std::mem::take(&mut pixels);
                let (mine, rest) = taken.split_at_mut(height as usize * stride);
                pixels = rest;
                let taken = std::mem::take(&mut history);
                let kept = (height as usize * stride).min(taken.len());
                let (past, rest) = taken.split_at_mut(kept);
                history = rest;
                if rows.is_empty() {
                    memory.dirty.clear();
                    (memory.gained, memory.lost) = (0, 0);
                    return None;
                }
                Some((rows, mine, past, memory))
            });
        parallel::run_at_once(work, |(rows, pixels, history, memory)| {
            if !history.is_empty() {
                refining.catch_up(rows.clone(), pixels, history);
            }
            refining.band(rows, pixels, memory);
        });
        for memory in &self.bands[..count] {
            for &(index, extent) in &memory.dirty {
                self.dirty.insert(index);
                self.extents[index] = extent;
                self.dirty_area += self.grid.block_at(index).area();
                let (column, row) = (index % width, index / width);
                self.dirty_tiles.insert(self.grid.block_tile(column, row));
            }
            self.translucent = (self.translucent + memory.gained).saturating_sub(memory.lost);
        }
        self.candidate.clear();
    }

    pub(crate) fn is_dirty(&self) -> bool {
        self.dirty_area > 0
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "approximate area ratio for strategy heuristics"
    )]
    pub(crate) fn dirty_fraction(&self) -> f64 {
        let area = self.grid.size.area();
        if area == 0 {
            0.0
        } else {
            self.dirty_area as f64 / area as f64
        }
    }

    pub(crate) fn dirty_tiles(&self) -> &BitSet {
        &self.dirty_tiles
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "approximate tile ratio for strategy heuristics"
    )]
    pub(crate) fn dirty_tile_fraction(&self) -> f64 {
        let tiles = self.grid.tile_count();
        if tiles == 0 {
            0.0
        } else {
            self.dirty_tiles.iter().count() as f64 / tiles as f64
        }
    }

    pub(crate) fn dirty_blocks(&self) -> impl Iterator<Item = PixelRect> + '_ {
        self.dirty.iter().map(|index| self.grid.block_at(index))
    }

    /// Tight bounding box of changed pixels in each dirty block from the last refinement (requires
    /// [`bound_changes`](Self::bound_changes)).
    pub(crate) fn changes(&self) -> impl Iterator<Item = PixelRect> + '_ {
        self.dirty.iter().map(|index| self.extents[index])
    }

    /// Copies `rect` tightly packed into `out`.
    pub(crate) fn copy_rect(&self, rect: PixelRect, out: &mut [u8]) {
        let stride = self.grid.size.width as usize * 4;
        let row_len = rect.width as usize * 4;
        for (y, out) in (rect.y..rect.bottom()).zip(out.chunks_exact_mut(row_len)) {
            let start = y as usize * stride + rect.x as usize * 4;
            out.copy_from_slice(&self.pixels[start..start + row_len]);
        }
    }
}

impl Refining<'_> {
    /// Syncs outdated blocks in `rows` from `pixels` into `history`.
    fn catch_up(&self, rows: Range<usize>, pixels: &[u8], history: &mut [u8]) {
        let grid = self.grid;
        let width = grid.block_columns();
        let stride = grid.size.width as usize * 4;
        let top = grid.block_y[rows.start];
        for row in rows {
            for run in self.outdated.runs(row, width) {
                let span = grid.block_x[run.start] as usize * 4..grid.block_x[run.end] as usize * 4;
                for y in grid.block_y[row] - top..grid.block_y[row + 1] - top {
                    let line = y as usize * stride;
                    let span = line + span.start..line + span.end;
                    history[span.clone()].copy_from_slice(&pixels[span]);
                }
            }
        }
    }

    fn band(&self, rows: Range<usize>, pixels: &mut [u8], memory: &mut Band) {
        let grid = self.grid;
        let width = grid.block_columns();
        let stride = grid.size.width as usize * 4;
        let top = grid.block_y[rows.start];
        memory.scratch.resize(stride, 0);
        memory.extents.resize(width, PixelRect::default());
        memory.dirty.clear();
        let (mut gained, mut lost) = (0, 0);
        let frame_size = self.frame.size();
        for row in rows {
            // Coalesce horizontally adjacent candidate blocks into one span per scanline.
            for run in self.candidate.runs(row, width) {
                let rect = PixelRect::from_edges(
                    grid.block_x[run.start],
                    grid.block_y[row],
                    grid.block_x[run.end],
                    grid.block_y[row + 1],
                )
                .and_then(|rect| rect.intersection(PixelRect::from_size(frame_size)));
                let Some(rect) = rect else {
                    continue;
                };
                for y in rect.y..rect.bottom() {
                    let span = &mut memory.scratch[..rect.width as usize * 4];
                    let opaque = kernel::to_straight_rgba(
                        self.frame.span(y, rect.x, rect.width),
                        self.frame.format(),
                        self.frame.alpha(),
                        span,
                    );
                    if let Some(colors) = self.colors {
                        colors.convert_rgba(span);
                    }
                    let line = &mut pixels[(y - top) as usize * stride..][..stride];
                    for block in run.clone() {
                        let left = grid.block_x[block].max(rect.x);
                        let right = grid.block_x[block + 1].min(rect.right());
                        if left >= right {
                            continue;
                        }
                        let new =
                            &span[(left - rect.x) as usize * 4..(right - rect.x) as usize * 4];
                        let old = &mut line[left as usize * 4..right as usize * 4];
                        if new == old {
                            continue;
                        }
                        if !opaque || self.counting {
                            gained += translucent(new);
                            lost += translucent(old);
                        }
                        // Without tight bounding, a 1×1 rect is enough to mark the block dirty.
                        let (start, len) = if self.bounding {
                            changed(old, new)
                        } else {
                            (0, 1)
                        };
                        let extent = &mut memory.extents[block];
                        *extent = extent.bounding_union(PixelRect::new(left + start, y, len, 1));
                        old.copy_from_slice(new);
                    }
                }
            }
            for (column, extent) in memory.extents.iter_mut().enumerate() {
                if !extent.is_empty() {
                    let index = row * width + column;
                    memory.dirty.push((index, std::mem::take(extent)));
                }
            }
        }
        (memory.gained, memory.lost) = (gained, lost);
    }
}

/// Returns `(start, len)` in pixels covering the first through last differing pixels in a row.
fn changed(old: &[u8], new: &[u8]) -> (u32, u32) {
    let pairs = || old.as_chunks::<4>().0.iter().zip(new.as_chunks::<4>().0);
    let first = pairs().position(|(old, new)| old != new).unwrap_or(0);
    let last = pairs().rposition(|(old, new)| old != new);
    let count = |pixels: usize| u32::try_from(pixels).unwrap_or(u32::MAX);
    (count(first), count(last.map_or(0, |last| last + 1 - first)))
}

/// Partitions `rows` block rows into `count` bands with roughly equal candidate pixel counts.
fn cut_bands(
    blocks: impl Iterator<Item = (usize, u64)>,
    total: u64,
    count: usize,
    rows: usize,
) -> [usize; parallel::MOST_THREADS + 1] {
    let mut cuts = [rows; parallel::MOST_THREADS + 1];
    cuts[0] = 0;
    let mut next = 1;
    let mut sum = 0;
    for (row, pixels) in blocks {
        sum += pixels;
        while next < count && sum * count as u64 >= total * next as u64 {
            cuts[next] = row + 1;
            next += 1;
        }
    }
    cuts
}

fn translucent(rgba: &[u8]) -> u64 {
    let (pixels, _) = rgba.as_chunks::<4>();
    pixels.iter().filter(|pixel| pixel[3] != 255).count() as u64
}

#[cfg(test)]
mod tests {
    use tgk_core::{AlphaMode, FrameBuffer, PixelFormat};

    use super::*;

    const CELL_TILE: PixelSize = PixelSize::new(256, 272);

    fn frame(size: PixelSize, color: [u8; 4]) -> FrameBuffer {
        let mut buffer = FrameBuffer::new(size, PixelFormat::Bgra8, AlphaMode::Premultiplied);
        for pixel in buffer.pixels_mut().as_chunks_mut::<4>().0 {
            *pixel = color;
        }
        buffer
    }

    #[test]
    fn blocks_never_straddle_tiles() {
        let grid = Grid::new(PixelSize::new(1600, 1020), CELL_TILE);
        assert_eq!(grid.tile_x, [0, 256, 512, 768, 1024, 1280, 1536, 1600]);
        assert_eq!(grid.tile_y, [0, 272, 544, 816, 1020]);
        assert_eq!(grid.tile_count(), 7 * 4);
        assert_eq!(grid.tile(8), PixelRect::new(256, 272, 256, 272));
        assert_eq!(grid.tile(27), PixelRect::new(1536, 816, 64, 204));
        // Tile rows of 272 pixels split into 64, 64, 64, 64 and 16.
        assert_eq!(&grid.block_y[..7], [0, 64, 128, 192, 256, 272, 336]);
        for row in 0..grid.block_rows() {
            for column in 0..grid.block_columns() {
                let block = grid.block(column, row);
                let tile = grid.tile(grid.block_tile(column, row));
                assert_eq!(block.intersection(tile), Some(block), "{block} in {tile}");
                assert!(block.width <= BLOCK && block.height <= BLOCK);
            }
        }
    }

    #[test]
    fn rectangles_touch_the_blocks_they_overlap() {
        let grid = Grid::new(PixelSize::new(300, 100), PixelSize::new(150, 100));
        // Columns 0, 64, 128, 150, 214, 278, 300.
        assert_eq!(grid.block_x, [0, 64, 128, 150, 214, 278, 300]);
        assert_eq!(
            grid.blocks_touching(PixelRect::new(64, 0, 1, 1)),
            (1..2, 0..1)
        );
        assert_eq!(
            grid.blocks_touching(PixelRect::new(63, 63, 2, 2)),
            (0..2, 0..2)
        );
        assert_eq!(
            grid.blocks_touching(PixelRect::new(140, 70, 160, 30)),
            (2..6, 1..2)
        );
    }

    #[test]
    fn refinement_finds_exactly_what_changed() {
        let size = PixelSize::new(300, 200);
        let mut shadow = Shadow::new(size, PixelSize::new(150, 100), None);
        let gray = frame(size, [9, 9, 9, 255]);
        shadow.refine(gray.view());
        assert!(shadow.is_dirty());
        assert!((shadow.dirty_fraction() - 1.0).abs() < 1e-9);
        assert!(shadow.is_opaque());
        assert!(!shadow.has_candidates());

        // A change of one pixel in a frame whose damage claims much more.
        let mut changed = frame(size, [9, 9, 9, 255]);
        changed.row_mut(150)[200 * 4..201 * 4].copy_from_slice(&[1, 2, 3, 255]);
        shadow.mark(PixelRect::new(0, 100, 300, 100));
        shadow.refine(changed.view());
        let dirty: Vec<PixelRect> = shadow.dirty_blocks().collect();
        assert_eq!(dirty, [PixelRect::new(150, 100, 64, 64)]);
        assert_eq!(shadow.dirty_tiles().iter().collect::<Vec<_>>(), [3]);
        assert_eq!(
            &shadow.pixels()[(150 * 300 + 200) * 4..][..4],
            [3, 2, 1, 255]
        );
        // Unchanged damage is not dirty.
        shadow.mark(PixelRect::new(0, 0, 300, 200));
        shadow.refine(changed.view());
        assert!(!shadow.is_dirty());
        assert_eq!(shadow.dirty_tile_fraction(), 0.0);
    }

    #[test]
    fn bands_are_cut_at_equal_shares_of_the_candidate_pixels() {
        let rows = |range: std::ops::Range<usize>| range.map(|row| (row, 100));
        assert_eq!(cut_bands(rows(0..10), 1000, 2, 10)[..3], [0, 5, 10]);
        // Only rows 4 to 7 hold candidates: the bands share them, not the rows.
        assert_eq!(cut_bands(rows(4..8), 400, 2, 10)[..3], [0, 6, 10]);
        assert_eq!(cut_bands(rows(0..10), 1000, 1, 10)[..2], [0, 10]);
        // A row of more than a share ends a band of it, the band after taking none.
        let heavy = [(0, 100), (1, 1000), (2, 100)].into_iter();
        assert_eq!(cut_bands(heavy, 1200, 3, 3)[..4], [0, 2, 2, 3]);
    }

    #[test]
    fn large_refinements_in_bands_find_exactly_what_changed() {
        // 2048×1536: three million candidate pixels, refined in bands where there are threads.
        let size = PixelSize::new(2048, 1536);
        let mut shadow = Shadow::new(size, PixelSize::new(256, 256), None);
        let gray = frame(size, [9, 9, 9, 255]);
        shadow.refine(gray.view());
        assert!((shadow.dirty_fraction() - 1.0).abs() < 1e-9);
        assert!(shadow.is_opaque());
        // Pixels changed across every band, two of them translucent, under damage that claims
        // the whole frame.
        let mut changed = frame(size, [9, 9, 9, 255]);
        let points = [(5, 3), (1500, 400), (77, 900), (2047, 1535), (1024, 768)];
        for (index, &(x, y)) in points.iter().enumerate() {
            let alpha = if index < 2 { 128 } else { 255 };
            changed.row_mut(y)[x as usize * 4..][..4].copy_from_slice(&[1, 2, 3, alpha]);
        }
        shadow.mark_all();
        shadow.refine(changed.view());
        let mut dirty: Vec<PixelRect> = shadow.dirty_blocks().collect();
        dirty.sort_by_key(|rect| (rect.y, rect.x));
        let mut expected: Vec<PixelRect> = points
            .iter()
            .map(|&(x, y)| PixelRect::new(x / 64 * 64, y / 64 * 64, 64, 64))
            .collect();
        expected.sort_by_key(|rect| (rect.y, rect.x));
        assert_eq!(dirty, expected);
        assert_eq!(shadow.dirty_area, 5 * 64 * 64);
        assert!(!shadow.is_opaque());
        assert_eq!(shadow.translucent, 2);
        // Premultiplied BGRA becomes straight RGBA.
        for (index, &(x, y)) in points.iter().enumerate() {
            let at = (y as usize * 2048 + x as usize) * 4;
            let expected = if index < 2 {
                [6, 4, 2, 128]
            } else {
                [3, 2, 1, 255]
            };
            assert_eq!(shadow.pixels()[at..at + 4], expected, "({x}, {y})");
        }
        // Back to gray: opaque again.
        shadow.mark_all();
        shadow.refine(gray.view());
        assert!(shadow.is_opaque());
        assert_eq!(shadow.dirty_blocks().count(), 5);
    }

    #[test]
    fn history_holds_the_picture_before() {
        // Large enough to refine in parallel bands, modifying scattered spots each step.
        let size = PixelSize::new(1600, 1200);
        let mut shadow = Shadow::new(size, PixelSize::new(256, 256), None);
        assert_eq!(shadow.history(), None);
        shadow.keep_history();
        let mut before = shadow.pixels().to_vec();
        let mut picture = frame(size, [9, 9, 9, 255]);
        for step in 0..6_u32 {
            for index in 0..40 {
                let (x, y) = ((index * 397 + step * 131) % 1600, (index * 83) % 1200);
                let value = step.to_le_bytes()[0] + 10;
                picture.row_mut(y)[x as usize * 4..][..4].copy_from_slice(&[value, 0, 0, 255]);
            }
            shadow.mark_all();
            shadow.refine(picture.view());
            assert!(shadow.is_dirty());
            assert!(shadow.history() == Some(&before[..]), "step {step}");
            before = shadow.pixels().to_vec();
        }
        // With no pixel changes, history catches up to the current frame.
        shadow.mark_all();
        shadow.refine(picture.view());
        assert_eq!(shadow.history(), Some(shadow.pixels()));
    }

    #[test]
    fn rectangles_name_their_blocks() {
        let grid = Grid::new(PixelSize::new(300, 100), PixelSize::new(150, 100));
        // 6 block columns × 2 block rows.
        let indices: Vec<usize> = grid
            .block_indices(PixelRect::new(140, 70, 80, 30))
            .collect();
        assert_eq!(indices, [8, 9, 10]);
        assert_eq!(
            grid.block_indices(PixelRect::new(0, 0, 300, 100)).count(),
            12
        );
    }

    #[test]
    fn only_candidates_are_compared() {
        let size = PixelSize::new(128, 64);
        let mut shadow = Shadow::new(size, size, None);
        shadow.refine(frame(size, [0, 0, 0, 255]).view());
        // The whole frame changes, but only the right block is damaged.
        shadow.mark(PixelRect::new(100, 10, 5, 5));
        shadow.refine(frame(size, [255, 255, 255, 255]).view());
        assert_eq!(
            shadow.dirty_blocks().collect::<Vec<_>>(),
            [PixelRect::new(64, 0, 64, 64)]
        );
        assert_eq!(shadow.pixels()[0], 0, "the left block is untouched");
    }

    #[test]
    fn translucency_is_counted() {
        let size = PixelSize::new(64, 2);
        let mut shadow = Shadow::new(size, size, None);
        assert!(!shadow.is_opaque(), "a new shadow is transparent");
        shadow.refine(frame(size, [0, 0, 0, 255]).view());
        assert!(shadow.is_opaque());
        let mut half = frame(size, [0, 0, 0, 255]);
        half.row_mut(1)[..8].copy_from_slice(&[0, 0, 0, 128, 0, 0, 0, 0]);
        shadow.mark_all();
        shadow.refine(half.view());
        assert_eq!(shadow.translucent, 2);
        shadow.mark_all();
        shadow.refine(frame(size, [0, 0, 0, 255]).view());
        assert!(shadow.is_opaque());
    }

    #[test]
    fn frames_of_another_size_update_the_overlap() {
        let mut shadow = Shadow::new(PixelSize::new(100, 100), PixelSize::new(100, 100), None);
        shadow.refine(frame(PixelSize::new(50, 200), [1, 1, 1, 255]).view());
        assert_eq!(&shadow.pixels()[..4], [1, 1, 1, 255]);
        assert_eq!(&shadow.pixels()[60 * 4..][..4], [0; 4]);
    }

    #[test]
    fn rects_are_copied_row_by_row() {
        let size = PixelSize::new(4, 3);
        let mut shadow = Shadow::new(size, size, None);
        let mut picture = FrameBuffer::new(size, PixelFormat::Rgba8, AlphaMode::Straight);
        for (index, byte) in picture.pixels_mut().iter_mut().enumerate() {
            *byte = index.to_le_bytes()[0];
        }
        shadow.refine(picture.view());
        let mut rgba = [0; 2 * 2 * 4];
        shadow.copy_rect(PixelRect::new(1, 1, 2, 2), &mut rgba);
        assert_eq!(&rgba[..8], &picture.pixels()[20..28]);
        assert_eq!(&rgba[8..], &picture.pixels()[36..44]);
    }

    #[test]
    fn changes_are_bounded_to_the_pixel() {
        let size = PixelSize::new(500, 300);
        let mut shadow = Shadow::new(size, CELL_TILE, None);
        shadow.bound_changes();
        let mut frame = frame(size, [10, 20, 30, 255]);
        shadow.refine(frame.view());
        let spots = [(3, 4), (60, 9), (64, 5), (499, 299), (300, 100), (310, 140)];
        for (x, y) in spots {
            frame.row_mut(y)[x as usize * 4] = 99;
        }
        shadow.mark_all();
        shadow.refine(frame.view());
        let changes: Vec<_> = shadow.dirty_blocks().zip(shadow.changes()).collect();
        assert_eq!(changes.len(), 5, "{changes:?}");
        for (block, extent) in changes {
            let within = spots.map(|(x, y)| PixelRect::new(x, y, 1, 1));
            let within = within.into_iter().filter(|&spot| block.covers(spot));
            assert_eq!(Some(extent), within.reduce(PixelRect::bounding_union));
        }
    }

    #[test]
    fn bit_sets_iterate_their_members() {
        let mut set = BitSet::with_len(200);
        for index in [0, 63, 64, 130, 199] {
            set.insert(index);
        }
        assert_eq!(set.iter().collect::<Vec<_>>(), [0, 63, 64, 130, 199]);
        // Treat bitset indices as a 2D grid.
        let runs = |row, width| {
            let runs = set.runs(row, width).map(|run| (run.start, run.end));
            runs.collect::<Vec<_>>()
        };
        assert_eq!(runs(0, 70), [(0, 1), (63, 65)]);
        assert_eq!(runs(1, 50), [(13, 15)]);
        assert_eq!(runs(4, 40), [(39, 40)]);
        assert_eq!(runs(2, 40), []);
        assert!(set.contains(130) && !set.contains(131));
        set.clear();
        assert!(set.is_empty());
    }
}
