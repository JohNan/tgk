//! Detects translated regions between frames, such as a scrolling page or a dragged map.
//!
//! Terminals can copy pixels already on screen to a new position, avoiding a full retransmit when
//! content merely moves. [`Motion`] finds these regions in three steps:
//!
//! 1. Scan both frames for *anchors*: small patches selected purely by the hash of their own
//!    pixels, so identical content produces the same anchors wherever it moves.
//! 2. Let anchors that appear once in each frame vote on the pixel offset between them.
//! 3. Verify the winning offset block by block against the actual pixels, then greedily pick the
//!    largest matching rectangles and expand their edges outward as far as pixels still match.
//!
//! Because every reused pixel is verified in step 3, a wrong guess never corrupts output; it
//! simply reuses nothing.

use std::cmp::Reverse;
use std::ops::Range;

use tgk_core::{PixelRect, PixelSize, parallel};

use super::to_f64;
use crate::shadow::{BitSet, Shadow};

/// Anchor width in pixels (wide enough to span a few characters and distinguish text lines).
const WIDTH: usize = 64;

/// Column ranges in a patch's top row used to decide whether it is an anchor. Spreading samples
/// across the width avoids collisions from repetitive local patterns in text or line art.
const DECISIVE: [Range<usize>; 3] = [0..8, 28..32, 60..64];

/// Rows hashed to identify an anchor. Including adjacent rows at the top prevents false matches
/// shifted by one row in line-doubled images.
const ROWS: [usize; 5] = [0, 1, 2, 6, 12];

/// Maximum anchors kept per frame (and per worker thread during scanning). Excess candidates are
/// thinned out deterministically by hash.
const MOST_ANCHORS: usize = 512;

/// Pixel budget for the center band searched first. Most scrolling crosses the middle of the dirty
/// region, and scanning an entire large frame takes several times longer.
const MIDDLE_PIXELS: u32 = 1 << 20;

/// Minimum anchor votes needed to accept a candidate shift.
const FEWEST_VOTES: u32 = 4;

/// Maximum distinct candidate shifts tracked during voting; any beyond this are ignored.
const MOST_DISTANCES: usize = 256;

/// Maximum rectangles copied in one frame (each copy command can take milliseconds in some
/// terminals).
pub(super) const MOST_MOVES: usize = 4;

/// Maximum pixels a matched rectangle's edges can expand outward (one block's width).
const MOST_GROWTH: u32 = 64;

/// Minimum changed pixels required to run motion detection; smaller updates are cheaper to send
/// directly.
const LEAST_PIXELS: u64 = 1 << 15;

/// Minimum fraction of changed pixels that must match before copying is worthwhile.
const WORTHWHILE: f64 = 0.125;

/// Maximum frames to skip between searches when no motion is found (e.g., during video playback).
const MOST_SKIPPED: u32 = 16;

/// Minimum pixels assigned per worker thread during anchor scanning (~1 ms of work).
const BAND_PIXELS: u64 = 1 << 18;

/// Pixel offset of moved content: pixels now at `(x, y)` came from `(x + dx, y + dy)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Shift {
    pub(super) dx: i32,
    pub(super) dy: i32,
}

impl Shift {
    /// Returns the source rectangle for `rect` in the previous frame, if it fits within `size`.
    pub(super) fn source(self, rect: PixelRect, size: PixelSize) -> Option<PixelRect> {
        let x = rect.x.checked_add_signed(self.dx)?;
        let y = rect.y.checked_add_signed(self.dy)?;
        let source = PixelRect::new(x, y, rect.width, rect.height);
        (source.right() <= size.width && source.bottom() <= size.height).then_some(source)
    }
}

/// Recognizable image patch identified by its pixel hash and top-left position.
#[derive(Debug, Clone, Copy)]
struct Anchor {
    hash: u64,
    x: u32,
    y: u32,
}

/// Hash-table entry for indexing anchors from the previous frame.
#[derive(Debug, Clone, Copy)]
enum Slot {
    Free,
    Unique(Anchor),
    /// Seen more than once, so it cannot uniquely determine a shift.
    Repeated(u64),
}

/// Anchors collected by a single worker thread.
#[derive(Debug, Clone)]
struct Band {
    found: Vec<Anchor>,
    /// Sampling shift: one in `1 << bits` candidates is kept.
    bits: u32,
}

impl Band {
    fn new() -> Self {
        Self {
            found: Vec::with_capacity(MOST_ANCHORS),
            bits: 0,
        }
    }

    fn clear(&mut self) {
        self.found.clear();
        self.bits = 0;
    }

    /// Keeps `anchor` if it passes the current sampling rate, thinning existing entries when full.
    fn push(&mut self, anchor: Anchor) {
        while self.found.len() == MOST_ANCHORS && self.bits < u64::BITS {
            self.bits += 1;
            self.found
                .retain(|anchor| is_sampled(anchor.hash, self.bits));
        }
        if self.found.len() < MOST_ANCHORS && is_sampled(anchor.hash, self.bits) {
            self.found.push(anchor);
        }
    }
}

/// Detects translated rectangles between consecutive frames.
#[derive(Debug, Clone)]
pub(super) struct Motion {
    bands: Vec<Band>,
    old: Vec<Anchor>,
    new: Vec<Anchor>,
    table: Vec<Slot>,
    votes: Vec<(Shift, u32)>,
    /// Per-block flag indicating whether the block's pixels match the shifted previous frame.
    matching: Vec<bool>,
    /// Blocks already covered by the rectangles in `moves`.
    covered: BitSet,
    moves: Vec<PixelRect>,
    /// Consecutive failed searches and remaining frames to skip before searching again.
    failures: u32,
    skipped: u32,
}

impl Motion {
    /// Creates a detector with all buffers pre-allocated for a surface of `shadow`'s size.
    pub(super) fn new(shadow: &Shadow) -> Self {
        let blocks = shadow.grid().block_count();
        let bands = parallel::share(shadow.size().area(), BAND_PIXELS);
        Self {
            bands: vec![Band::new(); bands],
            old: Vec::with_capacity(bands * MOST_ANCHORS),
            new: Vec::with_capacity(bands * MOST_ANCHORS),
            table: Vec::with_capacity(MOST_ANCHORS * 2),
            votes: Vec::with_capacity(MOST_DISTANCES),
            matching: vec![false; blocks],
            covered: BitSet::with_len(blocks),
            moves: Vec::with_capacity(MOST_MOVES),
            failures: 0,
            skipped: 0,
        }
    }

    /// Destination rectangles found by the last [`Motion::find`] call.
    pub(super) fn moves(&self) -> &[PixelRect] {
        &self.moves
    }

    pub(super) fn clear(&mut self) {
        self.moves.clear();
        self.covered.clear();
    }

    /// Searches the latest update in `shadow` for moved content. If enough changed pixels match a
    /// single shift, returns that shift and populates [`Motion::moves`].
    pub(super) fn find(&mut self, shadow: &Shadow) -> Option<Shift> {
        self.clear();
        let history = shadow.history()?;
        let changed: u64 = shadow.dirty_blocks().map(PixelRect::area).sum();
        if changed < LEAST_PIXELS {
            return None;
        }
        if self.skipped > 0 {
            self.skipped -= 1;
            return None;
        }
        let within = shadow.dirty_blocks().reduce(PixelRect::bounding_union)?;
        let middle = middle_of(within);
        for within in [
            Some(middle).filter(|&middle| middle != within),
            Some(within),
        ] {
            let guess = within.and_then(|within| self.guess(history, shadow, within));
            let Some(shift) = guess else {
                continue;
            };
            self.check(history, shadow, shift);
            if to_f64(self.cover(shadow)) >= to_f64(changed) * WORTHWHILE {
                for rect in &mut self.moves {
                    *rect = grown(*rect, history, shadow, shift);
                }
                self.failures = 0;
                return Some(shift);
            }
            self.clear();
        }
        self.failures += 1;
        // Back off exponentially so newly started motion is caught quickly while non-scrolling
        // updates stay cheap.
        self.skipped = (1 << self.failures.min(8)).min(MOST_SKIPPED) - 2;
        None
    }

    /// Returns the shift with the most unique anchor votes inside `within`.
    fn guess(&mut self, history: &[u8], shadow: &Shadow, within: PixelRect) -> Option<Shift> {
        let size = shadow.size();
        let mut old = std::mem::take(&mut self.old);
        let mut new = std::mem::take(&mut self.new);
        // Scan every row of the previous frame, but every third row of the new frame: even a single
        // surviving anchor per patch is enough to vote.
        let mut bits = self.scan(history, size, within, 1, &mut old);
        bits = bits.max(self.scan(shadow.pixels(), size, within, 3, &mut new));
        // Apply the same sampling threshold to both sets so matching anchors stay paired.
        loop {
            old.retain(|anchor| is_sampled(anchor.hash, bits));
            new.retain(|anchor| is_sampled(anchor.hash, bits));
            if old.len().max(new.len()) <= MOST_ANCHORS || bits == u64::BITS {
                break;
            }
            bits += 1;
        }
        identify(&mut old, history, size);
        identify(&mut new, shadow.pixels(), size);
        self.index(&old);
        self.votes.clear();
        for anchor in &new {
            let Some(before) = self.unique(anchor.hash) else {
                continue;
            };
            let shift = Shift {
                dx: before.x.cast_signed() - anchor.x.cast_signed(),
                dy: before.y.cast_signed() - anchor.y.cast_signed(),
            };
            if shift == (Shift { dx: 0, dy: 0 }) {
                continue;
            }
            if let Some((_, votes)) = self.votes.iter_mut().find(|(known, _)| *known == shift) {
                *votes += 1;
            } else if self.votes.len() < MOST_DISTANCES {
                self.votes.push((shift, 1));
            }
        }
        (self.old, self.new) = (old, new);
        let (shift, votes) = self.votes.iter().copied().max_by_key(|&(_, votes)| votes)?;
        (votes >= FEWEST_VOTES).then_some(shift)
    }

    /// Scans every `step`-th row of `within` in `picture` for candidate anchors. Returns the
    /// highest sampling shift (`bits`) used by any worker band.
    fn scan(
        &mut self,
        picture: &[u8],
        size: PixelSize,
        within: PixelRect,
        step: usize,
        out: &mut Vec<Anchor>,
    ) -> u32 {
        out.clear();
        let height = within.height as usize;
        let count = parallel::share(within.area() / step as u64, BAND_PIXELS).min(height);
        while self.bands.len() < count {
            self.bands.push(Band::new());
        }
        let pixels = picture.as_chunks::<4>().0;
        let width = size.width as usize;
        let (left, right) = (within.x as usize, within.right() as usize);
        let work = parallel::split(height, count).zip(&mut self.bands);
        parallel::run_at_once(work, |(rows, found)| {
            found.clear();
            let rows = rows.map(|row| within.y as usize + row);
            for y in rows.filter(|y| y % step == 0) {
                let row = &pixels[y * width..][left..right];
                let mut before = None;
                for (x, patch) in (left..).zip(row.windows(WIDTH)) {
                    // Skip flat runs; only start candidates at horizontal color transitions.
                    if before
                        .replace(patch[0])
                        .is_none_or(|before| before == patch[0])
                    {
                        continue;
                    }
                    let decisive = DECISIVE.into_iter();
                    let hash = decisive.fold(0, |hash, part| hash_row(hash, &patch[part]));
                    if is_sampled(hash, found.bits) {
                        let position = |at: usize| u32::try_from(at).unwrap_or(u32::MAX);
                        found.push(Anchor {
                            hash,
                            x: position(x),
                            y: position(y),
                        });
                    }
                }
            }
        });
        out.reserve(count * MOST_ANCHORS);
        for band in &self.bands[..count] {
            out.extend_from_slice(&band.found);
        }
        let bits = self.bands[..count].iter().map(|band| band.bits).max();
        bits.unwrap_or(0)
    }

    /// Indexes the previous frame's anchors by hash, marking collisions as repeated.
    fn index(&mut self, anchors: &[Anchor]) {
        self.table.clear();
        self.table
            .resize((anchors.len() * 2).next_power_of_two().max(2), Slot::Free);
        for &anchor in anchors {
            let at = self.slot(anchor.hash);
            self.table[at] = match self.table[at] {
                Slot::Free => Slot::Unique(anchor),
                _ => Slot::Repeated(anchor.hash),
            };
        }
    }

    /// Returns the table slot for `hash`, or the first free slot where it can be inserted.
    fn slot(&self, hash: u64) -> usize {
        let mask = self.table.len() - 1;
        let mut at = (hash >> 32) as usize & mask;
        while match self.table[at] {
            Slot::Free => false,
            Slot::Unique(Anchor { hash: known, .. }) | Slot::Repeated(known) => known != hash,
        } {
            at = (at + 1) & mask;
        }
        at
    }

    fn unique(&self, hash: u64) -> Option<Anchor> {
        match self.table[self.slot(hash)] {
            Slot::Unique(anchor) => Some(anchor),
            _ => None,
        }
    }

    /// Marks every block whose current pixels exactly match `history` offset by `shift`.
    fn check(&mut self, history: &[u8], shadow: &Shadow, shift: Shift) {
        let grid = shadow.grid();
        let (columns, rows) = (grid.block_columns(), grid.block_rows());
        let count = parallel::share(shadow.size().area(), BAND_PIXELS * 2).min(rows);
        let share = rows.div_ceil(count) * columns;
        let work = self.matching.chunks_mut(share).enumerate();
        parallel::run_at_once(work, |(band, matching)| {
            for (index, matches) in (band * share..).zip(matching) {
                let block = grid.block_at(index);
                *matches = moved_by(shift, block, history, shadow);
            }
        });
    }

    /// Greedily selects up to `MOST_MOVES` rectangles of matching blocks covering the most dirty
    /// pixels, returning the total dirty pixels covered.
    fn cover(&mut self, shadow: &Shadow) -> u64 {
        self.covered.clear();
        let grid = shadow.grid();
        let (columns, rows) = (grid.block_columns(), grid.block_rows());
        let mut total = 0;
        while self.moves.len() < MOST_MOVES {
            // Sweep row spans (top..=bottom), dropping columns that stop matching so each
            // horizontal run is an all-matching rectangle. Break ties in dirty-pixel gain by
            // preferring fewer blocks.
            let mut best = (0, Reverse(0), 0..0, 0..0);
            for top in 0..rows {
                let mut gains = [0_u64; MOST_COLUMNS];
                let mut usable = [true; MOST_COLUMNS];
                for bottom in top..rows {
                    let mut run = (0, 0);
                    for column in 0..columns.min(MOST_COLUMNS) {
                        let index = bottom * columns + column;
                        usable[column] &= self.matching[index];
                        if shadow.dirty().contains(index) && !self.covered.contains(index) {
                            gains[column] += grid.block(column, bottom).area();
                        }
                        if !usable[column] || run.0 == 0 && gains[column] == 0 {
                            run = (0, column + 1);
                            continue;
                        }
                        run.0 += gains[column];
                        let blocks = Reverse((column + 1 - run.1) * (bottom + 1 - top));
                        if (run.0, blocks) > (best.0, best.1) {
                            best = (run.0, blocks, run.1..column + 1, top..bottom + 1);
                        }
                    }
                }
            }
            let (gain, _, columns_of, rows_of) = best;
            if gain == 0 {
                break;
            }
            total += gain;
            for row in rows_of.clone() {
                for column in columns_of.clone() {
                    self.covered.insert(row * columns + column);
                }
            }
            let first = grid.block(columns_of.start, rows_of.start);
            let last = grid.block(columns_of.end - 1, rows_of.end - 1);
            self.moves.push(first.bounding_union(last));
        }
        total
    }
}

/// Returns whether every pixel in `rect` matches `history` offset by `shift`.
fn moved_by(shift: Shift, rect: PixelRect, history: &[u8], shadow: &Shadow) -> bool {
    let size = shadow.size();
    let stride = size.width as usize * 4;
    let len = rect.width as usize * 4;
    let line = |x: u32, y: u32| y as usize * stride + x as usize * 4;
    shift.source(rect, size).is_some_and(|source| {
        (0..rect.height).all(|row| {
            let now = line(rect.x, rect.y + row);
            let before = line(source.x, source.y + row);
            shadow.pixels()[now..now + len] == history[before..before + len]
        })
    })
}

/// Expands `rect` outward into adjacent pixels that also match `shift`.
fn grown(rect: PixelRect, history: &[u8], shadow: &Shadow, shift: Shift) -> PixelRect {
    let size = shadow.size();
    let moved = |x: u32, y: u32, width: u32, height: u32| {
        moved_by(shift, PixelRect::new(x, y, width, height), history, shadow)
    };
    let (mut x, mut y) = (rect.x, rect.y);
    let (mut width, mut height) = (rect.width, rect.height);
    for _ in 0..MOST_GROWTH {
        if y > 0 && moved(x, y - 1, width, 1) {
            (y, height) = (y - 1, height + 1);
        }
        if y + height < size.height && moved(x, y + height, width, 1) {
            height += 1;
        }
    }
    // Shrink the allowed horizontal expansion to the minimum that matches across all rows.
    let mut left = x.min(MOST_GROWTH);
    let mut right = (size.width - x - width).min(MOST_GROWTH);
    for row in y..y + height {
        while left > 0 && !moved(x - left, row, left, 1) {
            left -= 1;
        }
        while right > 0 && !moved(x + width, row, right, 1) {
            right -= 1;
        }
    }
    x -= left;
    width += left + right;
    PixelRect::new(x, y, width, height)
}

/// Maximum block columns considered by `cover` (enough for a ~16,000 px wide surface).
const MOST_COLUMNS: usize = 256;

/// Returns a centered horizontal band of `rect` containing roughly [`MIDDLE_PIXELS`] pixels, or
/// all of `rect` if it is already smaller.
fn middle_of(rect: PixelRect) -> PixelRect {
    let rows = (MIDDLE_PIXELS / rect.width.max(1)).min(rect.height);
    PixelRect::new(rect.x, rect.y + (rect.height - rows) / 2, rect.width, rows)
}

/// Replaces each anchor's coarse selection hash with a full hash of all its `ROWS`, dropping
/// anchors that extend past the image bounds.
fn identify(anchors: &mut Vec<Anchor>, picture: &[u8], size: PixelSize) {
    let pixels = picture.as_chunks::<4>().0;
    let width = size.width as usize;
    anchors.retain_mut(|anchor| {
        let (x, y) = (anchor.x as usize, anchor.y as usize);
        if x + WIDTH > width || y + ROWS[ROWS.len() - 1] >= size.height as usize {
            return false;
        }
        anchor.hash = ROWS.iter().fold(anchor.hash, |hash, row| {
            hash_wide(hash, &pixels[(y + row) * width + x..][..WIDTH])
        });
        true
    });
}

/// Hashes a short slice of RGBA pixels into `hash`.
fn hash_row(hash: u64, row: &[[u8; 4]]) -> u64 {
    let pairs = row.as_chunks::<2>().0.iter();
    pairs.fold(hash, |hash, &pair| mixed(hash, word(pair)))
}

/// Hashes a row using four independent accumulators for instruction-level parallelism.
fn hash_wide(hash: u64, row: &[[u8; 4]]) -> u64 {
    let mut parts = [hash, !hash, hash.rotate_left(21), hash.rotate_left(42)];
    for pixels in row.as_chunks::<8>().0 {
        for (part, &pair) in parts.iter_mut().zip(pixels.as_chunks::<2>().0) {
            *part = mixed(*part, word(pair));
        }
    }
    parts.into_iter().fold(hash, mixed)
}

fn word(pair: [[u8; 4]; 2]) -> u64 {
    let [first, second] = pair.map(u32::from_le_bytes);
    u64::from(second) << 32 | u64::from(first)
}

fn mixed(hash: u64, word: u64) -> u64 {
    let product = (hash ^ word)
        .wrapping_add(0x9e37_79b9_7f4a_7c15)
        .wrapping_mul(0xd6e8_feb8_6659_fd93);
    product ^ (product >> 32)
}

/// Keeps roughly 1 in `2^bits` hashes deterministically.
fn is_sampled(hash: u64, bits: u32) -> bool {
    hash.trailing_zeros() >= bits
}

#[cfg(test)]
mod tests {
    use tgk_core::{AlphaMode, FrameBuffer, PixelFormat};

    use super::*;
    use crate::test_rng::Rng;

    const SIZE: PixelSize = PixelSize::new(640, 512);

    /// Builds a `Shadow` after rendering `first` followed by `second`.
    fn shown(first: impl Fn(u32, u32) -> [u8; 4], second: impl Fn(u32, u32) -> [u8; 4]) -> Shadow {
        let mut shadow = Shadow::new(SIZE, PixelSize::new(256, 256), None);
        shadow.keep_history();
        show(&mut shadow, first);
        show(&mut shadow, second);
        shadow
    }

    fn show(shadow: &mut Shadow, paint: impl Fn(u32, u32) -> [u8; 4]) {
        let mut frame = FrameBuffer::new(SIZE, PixelFormat::Rgba8, AlphaMode::Straight);
        for y in 0..SIZE.height {
            for (x, pixel) in (0..).zip(frame.row_mut(y).as_chunks_mut::<4>().0) {
                *pixel = paint(x, y);
            }
        }
        shadow.mark_all();
        shadow.refine(frame.view());
    }

    /// Synthetic text page where each glyph is deterministically generated from its position.
    fn page(x: u32, y: u32) -> [u8; 4] {
        let (line, within) = (y / 20, y % 20);
        let letter = Rng::new(u64::from(line) << 32 | u64::from(x / 8)).next_u64();
        let ink = within < 12
            && x % 8 < 7
            && letter >> (within / 2 * 7 + x % 8) & 1 == 1
            && (40..600).contains(&x);
        if ink {
            [30, 30, 40, 255]
        } else {
            [250, 250, 245, 255]
        }
    }

    /// Verifies every pixel of each detected move against `history` and returns the count of
    /// uncovered dirty blocks.
    fn check_moves(shadow: &Shadow, motion: &Motion, shift: Shift) -> usize {
        let stride = SIZE.width as usize * 4;
        for &rect in motion.moves() {
            let source = shift.source(rect, SIZE).expect("within the picture");
            for row in 0..rect.height {
                let at = |rect: PixelRect| {
                    let start = (rect.y + row) as usize * stride + rect.x as usize * 4;
                    start..start + rect.width as usize * 4
                };
                assert!(
                    shadow.pixels()[at(rect)] == shadow.history().unwrap()[at(source)],
                    "{rect} from {source}"
                );
            }
        }
        shadow
            .dirty()
            .iter()
            .filter(|&index| !motion.covered.contains(index))
            .count()
    }

    #[test]
    fn a_scrolled_page_is_found_whichever_way_it_goes() {
        for (dx, dy) in [(0, 37), (0, -120), (9, 0), (-30, 14), (3, 3)] {
            let moved = |x: u32, y: u32| {
                // Fill newly exposed edges with the background color.
                let at = (x.checked_add_signed(dx), y.checked_add_signed(dy));
                match at {
                    (Some(x), Some(y)) => page(x, y),
                    _ => [250, 250, 245, 255],
                }
            };
            let shadow = shown(page, moved);
            let mut motion = Motion::new(&shadow);
            let shift = motion.find(&shadow).expect("the page moved");
            assert_eq!(shift, Shift { dx, dy });
            let left = check_moves(&shadow, &motion, shift);
            let changed = shadow.dirty().iter().count();
            assert!(left * 3 < changed, "{left} of {changed} blocks left");
        }
    }

    #[test]
    fn plain_text_is_found_in_any_two_colors() {
        // Anchor selection depends on pixel hashes, so verify it works across varied two-color
        // palettes.
        let mut rng = Rng::new(7);
        for _ in 0..12 {
            let [ink, paper] = [0; 2].map(|_| [rng.byte(), rng.byte(), rng.byte(), 255]);
            let recolored = |offset: u32| {
                move |x: u32, y: u32| {
                    if page(x, y + offset)[0] < 100 {
                        ink
                    } else {
                        paper
                    }
                }
            };
            let shadow = shown(recolored(0), recolored(12));
            let shift = Motion::new(&shadow).find(&shadow);
            assert_eq!(shift, Some(Shift { dx: 0, dy: 12 }), "{ink:?} {paper:?}");
        }
    }

    #[test]
    fn what_stays_in_place_is_not_moved() {
        // Scroll the main pane beneath a fixed header and beside a fixed sidebar.
        let scrolled = |offset: u32| {
            move |x: u32, y: u32| {
                if y < 70 {
                    [40, 90, 160, 255]
                } else if x < 130 {
                    page(x + 40, y + 3000)
                } else {
                    page(x, y + offset)
                }
            }
        };
        let shadow = shown(scrolled(0), scrolled(25));
        let mut motion = Motion::new(&shadow);
        let shift = motion.find(&shadow).expect("the page moved");
        assert_eq!(shift, Shift { dx: 0, dy: 25 });
        check_moves(&shadow, &motion, shift);
        // Expect the scrolled region to match to the pixel despite block boundaries; the blank
        // margin next to the sidebar may also be absorbed since it matches.
        let [rect] = motion.moves() else {
            panic!("{:?}", motion.moves());
        };
        assert_eq!((rect.y, rect.bottom()), (70, 512 - 25));
        assert!((120..=130).contains(&rect.x), "{rect}");
        assert_eq!(rect.right(), 640);
    }

    #[test]
    fn other_changes_are_not_taken_for_motion() {
        // Another page, a flat color, and noise.
        let other = shown(page, |x, y| page(x + 7000, y + 9000));
        let mut motion = Motion::new(&other);
        assert_eq!(motion.find(&other), None);
        assert_eq!(motion.moves(), []);
        let flat = shown(page, |_, _| [1, 2, 3, 255]);
        assert_eq!(Motion::new(&flat).find(&flat), None);
        let noise = |seed: u32| {
            move |x: u32, y: u32| {
                let value = Rng::new(u64::from(seed) << 48 | u64::from(y) << 24 | u64::from(x));
                let [r, g, b, ..] = { value }.next_u64().to_le_bytes();
                [r, g, b, 255]
            }
        };
        let replaced = shown(noise(1), noise(2));
        assert_eq!(Motion::new(&replaced).find(&replaced), None);
        // Translated noise should still be detected even though every pixel is a candidate anchor.
        let moved = shown(noise(1), |x, y| noise(1)(x + 5, y + 11));
        let shift = Motion::new(&moved).find(&moved);
        assert_eq!(shift, Some(Shift { dx: 5, dy: 11 }));
    }

    #[test]
    fn small_changes_are_not_searched() {
        let shadow = shown(
            page,
            |x, y| if x < 60 && y < 60 { [0; 4] } else { page(x, y) },
        );
        assert_eq!(Motion::new(&shadow).find(&shadow), None);
        let mut still = shown(page, |x, y| page(x, y + 5));
        show(&mut still, |x, y| page(x, y + 5));
        assert_eq!(Motion::new(&still).find(&still), None, "nothing changed");
    }

    #[test]
    fn searches_are_spaced_out_while_nothing_moves() {
        let mut shadow = Shadow::new(SIZE, PixelSize::new(256, 256), None);
        let mut motion = Motion::new(&shadow);
        shadow.keep_history();
        let mut searched = Vec::new();
        for frame in 0..60_u32 {
            show(&mut shadow, |x, y| page(x, y + frame * 2003));
            motion.votes.clear();
            motion.votes.push((Shift { dx: 1, dy: 1 }, 0));
            assert_eq!(motion.find(&shadow), None);
            if motion.votes.first() != Some(&(Shift { dx: 1, dy: 1 }, 0)) {
                searched.push(frame);
            }
        }
        // Searches immediately at first, then backs off between misses.
        assert_eq!(searched, [0, 1, 4, 11, 26, 41, 56]);
        // Once motion is found, every frame is searched again.
        show(&mut shadow, page);
        for offset in 1..40 {
            show(&mut shadow, |x, y| page(x, y + offset * 8));
            if motion.find(&shadow).is_some() {
                assert_eq!((motion.failures, motion.skipped), (0, 0));
                return;
            }
        }
        panic!("the scroll was never found");
    }
}
