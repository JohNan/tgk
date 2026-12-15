//! Presentation over an inline link (such as SSH), where pixel bytes travel directly over the
//! terminal stream.
//!
//! Normally the terminal holds the surface as a single full-resolution image, and each update sends
//! as few bytes as possible:
//!
//! - Content that only [moved](super::motion) is copied within the terminal.
//! - Remaining dirty pixels are patched precisely, encoded as [PNG](crate::encode) (with a
//!   256-color palette when that saves space).
//! - Patches use as much [`Detail`] as the link [allows](super::quality): color precision drops
//!   first (barely noticeable), then the resolution of only the changing regions.
//! - Once blocks stay still briefly, they refine to exact pixels a slice at a time so new updates
//!   are never stalled for long.
//!
//! Multi-part updates are staged in a hidden second frame and copied onto the displayed frame all
//! at once, preventing partial tears on slow links.
//!
//! When full-surface motion cannot keep up, whole coarse images temporarily replace the
//! full-resolution image until motion subsides, since a single coarse frame is smaller than
//! patching everything.
//!
//! On terminals that cannot edit images in place, small changes are drawn as
//! [overlays](super::overlay) and larger changes swap in a full image under the surface's alternate
//! image ID so the previous image stays visible until transmission completes.

use std::num::NonZeroU32;
use std::time::{Duration, Instant};

use tgk_core::kernel::{shrink, shrunk};
use tgk_core::{CellSize, PixelRect, PixelSize, Region, RegionScratch};
use tgk_protocol::base64;
use tgk_protocol::kitty::{
    CHUNK_LEN, Compose, FrameEdit, ImageId, Medium, Pixels, Put, Quiet, Transmit,
};
use tgk_protocol::sequence::Framing;
use tgk_term::ImageUpdates;

use super::motion::{MOST_MOVES, Motion};
use super::overlay::{MOST_OVERLAYS, Overlay, Overlays, whole_cells};
use super::quality::{After, Change, Detail, Frame, MOST_DIVISOR, Pace, Quality, Verdict};
use super::scale::{REFINE_AFTER, ScaleConfig};
use super::{
    Anchoring, Config, Layout, Placing, Presenter, Shown, Strategy, Tally, Written, area_len,
    delete, place, to_f64, transmit,
};
use crate::encode::{Effort, Encoder, Enlarged, Fidelity, Source, reserve_total, room_for_png};
use crate::shadow::Shadow;
use crate::transport::Stager;

/// Maximum patch rectangles per frame before merging (each edit can take milliseconds in some
/// terminals).
const MAX_PATCHES: usize = 4;

/// Maximum fraction of the surface to patch before a coarse whole image is cheaper.
const MOST_PATCHED: f64 = 0.6;

/// Fraction of the surface below which a change counts as small (e.g., typing a character or a
/// spinner).
const LITTLE: f64 = 0.1;

/// Maximum link time (in seconds) spent on one refinement slice.
const REFINE_SLICE: f64 = 0.05;

/// Fraction of a frame interval shared by new content and added refinement.
///
/// New content is written first. If it takes less than this fraction of the interval, refinement
/// of idle blocks is added to the same frame until both together reach this share.
const REFINE_SHARE: f64 = 0.5;

/// Multiple of full-image transfer time the surface must stay idle before re-sending a whole
/// exact-color image.
const STILL_FOR: f64 = 4.0;

/// Initial estimated wire bytes per pixel for `[near, exact]` encodings before any samples arrive.
const DENSITIES: [f64; 2] = [0.4, 1.0];

/// Exponential smoothing weight for wire bytes per pixel and encoding time per pixel.
const SMOOTHING: f64 = 0.3;

/// Minimum pixel count for a patch to update bytes-per-pixel estimates (smaller images are
/// dominated by headers).
const TELLING_PIXELS: u64 = 1 << 12;

/// Minimum pixel count for measuring per-pixel encoding speed.
const TIMED_PIXELS: u64 = 1 << 17;

/// How often to check that the terminal still holds the base image.
///
/// Ordinary updates do not reveal a missing base image: in-place edits do not ask for a reply,
/// and overlays are separate images that succeed on their own.
const CHECK_EVERY: Duration = Duration::from_secs(1);

/// Approximate escape-sequence framing overhead per transmitted chunk, in bytes.
const CHUNK_FRAMING: usize = 32;

/// Image frame numbers (counted from 1): the displayed frame and the hidden frame where updates
/// are assembled.
const SHOWN: NonZeroU32 = NonZeroU32::MIN;
const HIDDEN: NonZeroU32 = NonZeroU32::MIN.saturating_add(1);

/// Tracks a block that is not yet displayed at exact full-resolution fidelity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rough {
    /// When the block last changed, on the [pause clock](Presenter::pause_clock).
    changed: Instant,
    /// True if the block is downscaled, not merely palette-quantized.
    coarse: bool,
}

impl Rough {
    /// Combines two roughness records for a block containing regions of both.
    fn and(self, other: Self) -> Self {
        Self {
            changed: self.changed.max(other.changed),
            coarse: self.coarse || other.coarse,
        }
    }
}

/// Per-surface state for inline link presentation.
#[derive(Debug)]
pub(super) struct Link {
    updates: ImageUpdates,
    /// Draw small changes as overlays because the terminal cannot edit images in place.
    lays_over: bool,
    /// True if we can swap to a lower-resolution whole image and back without a blank gap.
    divides: bool,
    encoder: Encoder,
    pub(super) quality: Quality,
    /// Detects scrolled or panned regions when the terminal supports in-image copies.
    motion: Option<Motion>,
    overlays: Overlays,
    /// True once the hidden staging frame has been created on the current base image.
    hidden: bool,
    /// Timestamp of the last liveness check on the base image.
    checked_at: Option<Instant>,
    /// Timestamp of the last content change on the surface, on the
    /// [pause clock](Presenter::pause_clock).
    changed_at: Option<Instant>,
    /// Per-block roughness state, plus a scratch copy from before the current update.
    rough: Vec<Option<Rough>>,
    before: Vec<Option<Rough>>,
    /// Detected moves as `(destination, source)` pixel rectangles.
    moves: Vec<(PixelRect, PixelRect)>,
    /// Dirty-block pieces not covered by `moves`.
    rest: Vec<PixelRect>,
    /// Pending patch rectangles and whether each encoded losslessly at full resolution.
    patches: Vec<(PixelRect, bool)>,
    /// Smoothed wire bytes per pixel for `[near, exact]` encodings.
    densities: [f64; 2],
    /// Smoothed encoding time in seconds per pixel for near-color frames.
    encoding: f64,
    /// Scratch buffer for downscaled RGBA pixels.
    divided: Vec<u8>,
    /// Scratch buffer for the most recently encoded payload.
    data: Vec<u8>,
    region: Region,
    simplified: Region,
    scratch: RegionScratch,
}

/// Metadata for the payload written into [`Link::data`] by [`Link::encode`].
#[derive(Debug, Clone, Copy)]
struct Encoded {
    format: Format,
    size: PixelSize,
    /// Payload length in raw bytes (before base64 framing).
    len: usize,
    /// True if every pixel matches the source losslessly at full resolution.
    exact: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Png,
    /// Straight-alpha RGBA pixels, optionally zlib-compressed.
    Raw {
        compressed: bool,
    },
}

impl Encoded {
    /// Encoded wire size in bytes, including base64 and chunk framing.
    fn wire_len(self) -> usize {
        wire_len(self.len)
    }

    fn count(self, pixels: u64, tally: &mut Tally) {
        tally.add(pixels, self.len);
    }
}

impl Link {
    pub(super) fn new(config: &Config, shadow: &mut Shadow) -> Self {
        let updates = config.updates;
        // Fixed Unicode placeholders stay bound to one image ID, so swapping resolutions only works
        // if the old image stays visible until the new transmission finishes.
        let divides = config.anchoring != Anchoring::FixedText || config.atomic;
        let scale = ScaleConfig {
            // Without terminal acknowledgments we cannot measure link speed.
            enabled: config.scale.enabled && config.acknowledged && (divides || updates.edits),
            ..config.scale
        };
        let mut link = Self {
            updates,
            lays_over: config.lays_over(),
            divides,
            encoder: Encoder::new(),
            quality: Quality::new(scale, config.interval()),
            motion: None,
            overlays: Overlays::default(),
            hidden: false,
            checked_at: None,
            changed_at: None,
            rough: Vec::new(),
            before: Vec::new(),
            moves: Vec::with_capacity(MAX_PATCHES),
            rest: Vec::new(),
            patches: Vec::with_capacity(MAX_PATCHES),
            densities: DENSITIES,
            encoding: 0.0,
            divided: Vec::new(),
            data: Vec::new(),
            region: Region::new(),
            simplified: Region::new(),
            scratch: RegionScratch::default(),
        };
        link.start(shadow);
        link
    }

    /// Resets link state and pre-allocates buffers for a new `shadow`.
    pub(super) fn start(&mut self, shadow: &mut Shadow) {
        let grid = shadow.grid();
        let blocks = grid.block_count();
        self.hidden = false;
        self.rough.clear();
        self.rough.resize(blocks, None);
        self.before.clone_from(&self.rough);
        self.quality.reset();
        // Pre-allocate for worst-case sizes to avoid per-frame heap allocations.
        let size = shadow.size();
        reserve_total(&mut self.divided, area_len(shrunk(size, 2), 4));
        if self.sends_png() {
            self.encoder.reserve(size, MOST_DIVISOR);
            reserve_total(&mut self.data, room_for_png(area_len(size, 1)));
        } else {
            reserve_total(&mut self.data, area_len(size, 4));
        }
        // What remains to be sent is each changed block minus the moved rectangles. The top and
        // bottom edges of each moved rectangle can split a row of blocks, adding up to two bands.
        let bands = grid.block_rows() + 2 * MOST_MOVES;
        let rects = bands * grid.block_columns();
        reserve_total(&mut self.rest, rects);
        self.region.reserve_for(rects, bands, &mut self.scratch);
        self.simplified.reserve(MAX_PATCHES);
        shadow.bound_changes();
        if self.updates.edits && self.updates.copies {
            self.motion = Some(Motion::new(shadow));
            shadow.keep_history();
        }
    }

    /// Returns whether the terminal supports updating sub-regions (via in-place edits or overlays).
    fn can_patch(&self) -> bool {
        self.updates.edits || self.lays_over
    }

    /// Returns `true` if every pixel is exact and no overlays are active.
    ///
    /// This only applies while the surface is shown at full resolution, which callers check
    /// separately.
    pub(super) fn is_one_exact_image(&self) -> bool {
        self.rough.iter().all(Option::is_none) && self.overlays.is_empty()
    }

    /// Returns whether payloads are sent as PNG. Patches must match the base image format because
    /// terminals handle mixed formats inconsistently.
    fn sends_png(&self) -> bool {
        self.updates.png && (self.updates.png_edits || !self.updates.edits)
    }

    /// Encodes `rect` from `shadow` at `detail` into [`Link::data`]. When `detail` is coarse,
    /// either downscales the output dimensions (`squares = false`) or expands each averaged block
    /// back to `rect` size (`squares = true`).
    fn encode(
        &mut self,
        stager: &mut Stager,
        shadow: &Shadow,
        rect: PixelRect,
        detail: Detail,
        squares: bool,
    ) -> Encoded {
        let started = Instant::now();
        let stride = area_len(PixelSize::new(shadow.size().width, 1), 4);
        let start = rect.y as usize * stride + rect.x as usize * 4;
        let mut source = Source {
            pixels: &shadow.pixels()[start..],
            stride,
            size: rect.size(),
            opaque: shadow.is_opaque(),
            enlarged: None,
        };
        if let Detail::Coarse(side) = detail {
            let size = shrunk(rect.size(), side);
            self.divided.resize(area_len(size, 4), 0);
            let (pixels, opaque) = (source.pixels, source.opaque);
            shrink(pixels, stride, rect.size(), side, opaque, &mut self.divided);
            source = Source {
                pixels: &self.divided,
                stride: size.width as usize * 4,
                size,
                opaque,
                enlarged: squares.then_some(Enlarged {
                    side,
                    size: rect.size(),
                }),
            };
        }
        let size = source.shown();
        let (format, exact) = if self.sends_png() {
            let fidelity = if detail == Detail::Exact {
                Fidelity::Exact
            } else {
                Fidelity::Near
            };
            let data = &mut self.data;
            let exact = self
                .encoder
                .encode(source, fidelity, Effort::Balanced, data);
            (Format::Png, exact)
        } else {
            let (data, compressed) =
                stager.stage_inline(area_len(size, 4), |out| source.copy_to(out));
            self.data.clear();
            self.data.extend_from_slice(data);
            (Format::Raw { compressed }, true)
        };
        let encoded = Encoded {
            format,
            size,
            len: self.data.len(),
            exact: exact && !matches!(detail, Detail::Coarse(_)),
        };
        // Update density and encoding-speed estimates for future frames.
        let pixels = rect.area();
        let smooth = |known: &mut f64, total: f64| {
            *known += SMOOTHING * (total / to_f64(pixels.max(1)) - *known);
        };
        let bytes = to_f64(encoded.wire_len() as u64);
        match detail {
            Detail::Exact if pixels >= TELLING_PIXELS => smooth(&mut self.densities[1], bytes),
            Detail::Near if pixels >= TELLING_PIXELS => {
                smooth(&mut self.densities[0], bytes);
                if pixels >= TIMED_PIXELS {
                    smooth(&mut self.encoding, started.elapsed().as_secs_f64());
                }
            }
            _ => {}
        }
        encoded
    }

    /// Wraps [`Link::data`] as a protocol [`Pixels`] payload for `encoded`.
    fn pixels(&self, encoded: Encoded) -> Pixels<'_> {
        let data = Medium::Inline(&self.data);
        let PixelSize { width, height } = encoded.size;
        match encoded.format {
            Format::Png => Pixels::png(data),
            Format::Raw { compressed: false } => Pixels::rgba(width, height, data),
            Format::Raw { compressed: true } => Pixels::rgba(width, height, data).compressed(),
        }
    }

    /// Computes [moved regions](Link::moves) and remaining [patches](Link::patches) from the latest
    /// `shadow` update, snapping patches to `cell` boundaries when using overlays.
    fn find_changes(&mut self, shadow: &Shadow, cell: CellSize) {
        self.moves.clear();
        if let Some(motion) = &mut self.motion
            && let Some(shift) = motion.find(shadow)
        {
            let moves = motion.moves().iter();
            self.moves
                .extend(moves.filter_map(|&rect| Some((rect, shift.source(rect, shadow.size())?))));
        }
        self.rest.clear();
        for block in shadow.dirty_blocks() {
            without(block, &self.moves, &mut |part| self.rest.push(part));
        }
        self.region
            .set_rects(self.rest.iter().copied(), &mut self.scratch);
        self.region
            .simplify_into(MAX_PATCHES, &mut self.simplified, &mut self.scratch);
        self.patches.clear();
        for rect in self.simplified.rects() {
            // Tightly clip each coarse dirty block to the actual changed pixel bounds.
            let changed = shadow.changes().filter_map(|part| part.intersection(rect));
            if let Some(changed) = changed.reduce(PixelRect::bounding_union) {
                let patch = if self.lays_over {
                    whole_cells(changed, cell)
                } else {
                    changed
                };
                self.patches.push((patch, true));
            }
        }
    }

    /// Populates [`Link::patches`] with all blocks not currently shown at exact fidelity.
    fn find_rough(&mut self, shadow: &Shadow) {
        self.moves.clear();
        let blocks = self.rough.iter().enumerate();
        let rough = blocks.filter(|(_, rough)| rough.is_some());
        let rects = rough.map(|(index, _)| shadow.grid().block_at(index));
        self.region.set_rects(rects, &mut self.scratch);
        self.region
            .simplify_into(MAX_PATCHES, &mut self.simplified, &mut self.scratch);
        self.patches.clear();
        self.patches
            .extend(self.simplified.rects().map(|rect| (rect, true)));
    }

    /// Stages overlays for the current patches using up to `ids` available IDs, returning whether
    /// they fit.
    fn lay_patches(&mut self, ids: usize) -> bool {
        let rects = self.patches.iter().map(|&(rect, _)| rect);
        self.overlays.lay(rects, ids.min(MOST_OVERLAYS.into()))
    }

    /// Total pixel area of the current patches.
    fn patched(&self) -> u64 {
        self.patches.iter().map(|(rect, _)| rect.area()).sum()
    }

    /// Returns whether enough of the surface can be kept or copied that patching beats a whole
    /// coarse image.
    fn keeps_much(&self, pixels: u64) -> bool {
        !self.moves.is_empty() || to_f64(self.patched()) <= MOST_PATCHED * to_f64(pixels)
    }

    /// Classifies expected future updates after a full-resolution base image, based on the current
    /// frame (`time` after the previous one).
    fn changes_after(&self, pixels: u64, time: Duration) -> After {
        let share = to_f64(self.patched()) / to_f64(pixels.max(1));
        if !self.moves.is_empty() {
            After::Moving { share, time }
        } else if self.keeps_much(pixels) {
            After::Part(share)
        } else {
            After::All
        }
    }

    /// Returns whether this update should be assembled in the hidden frame before copying to
    /// `SHOWN`.
    fn is_staged(&self) -> bool {
        !self.moves.is_empty() || self.motion.is_some() && self.patches.len() > 1
    }

    /// Records the roughness state of all blocks affected by the update just sent in `detail`.
    fn commit(&mut self, shadow: &Shadow, detail: Detail, now: Instant) {
        self.hidden |= self.is_staged();
        self.overlays.commit();
        let grid = shadow.grid();
        let mut blocks = std::mem::take(&mut self.rough);
        self.before.clone_from(&blocks);
        let mut note = |index: usize, rect: PixelRect, rough: Option<Rough>| {
            // Preserve existing roughness for any part of the block outside `rect`.
            let rest = blocks[index].filter(|_| !rect.covers(grid.block_at(index)));
            blocks[index] = rest.into_iter().chain(rough).reduce(Rough::and);
        };
        for &(rect, source) in &self.moves {
            for index in grid.block_indices(rect) {
                let Some(part) = grid.block_at(index).intersection(rect) else {
                    continue;
                };
                // Moved pixels inherit the source blocks' roughness, with their change timestamp
                // reset to `now`.
                let (x, y) = (part.x - rect.x, part.y - rect.y);
                let from = PixelRect::new(source.x + x, source.y + y, part.width, part.height);
                let was = grid
                    .block_indices(from)
                    .filter_map(|from| self.before[from]);
                let rough = was.reduce(Rough::and).map(|was| Rough {
                    changed: now,
                    ..was
                });
                note(index, rect, rough);
            }
        }
        let coarse = matches!(detail, Detail::Coarse(_));
        for &(rect, exact) in &self.patches {
            let rect = if self.lays_over {
                rect
            } else {
                covered(rect, detail, shadow.size())
            };
            let rough = (coarse || !exact).then_some(Rough {
                changed: now,
                coarse,
            });
            for index in grid.block_indices(rect) {
                note(index, rect, rough);
            }
        }
        self.rough = blocks;
    }

    /// Selects the next rectangle of idle rough blocks to refine within `budget` bytes (at least
    /// one block), prioritizing coarse resolution over near colors.
    fn due(&self, shadow: &Shadow, budget: usize, now: Instant) -> Option<(PixelRect, Detail)> {
        let is_due = |index: usize, coarse: bool| {
            self.rough[index]
                .is_some_and(|rough| rough.coarse == coarse && rough.changed + REFINE_AFTER <= now)
        };
        let first = |coarse| (0..self.rough.len()).find(|&index| is_due(index, coarse));
        let (first, coarse) = match (first(true), first(false)) {
            (Some(index), _) => (index, true),
            (None, index) => (index?, false),
        };
        let grid = shadow.grid();
        let (columns, rows) = (grid.block_columns(), grid.block_rows());
        let (column, row) = (first % columns, first / columns);
        let most = to_f64(budget as u64) / self.densities[usize::from(!coarse)];
        let fits = |rect: PixelRect| to_f64(rect.area()) <= most;
        // Grow greedily across columns first, then downward across rows.
        let mut rect = grid.block(column, row);
        let mut end = column + 1;
        while end < columns && is_due(row * columns + end, coarse) {
            let wider = rect.bounding_union(grid.block(end, row));
            if !fits(wider) {
                break;
            }
            (rect, end) = (wider, end + 1);
        }
        for below in row + 1..rows {
            let taller = rect.bounding_union(grid.block(column, below));
            let mut blocks = (column..end).map(|column| below * columns + column);
            if !blocks.all(|index| is_due(index, coarse)) || !fits(taller) {
                break;
            }
            rect = taller;
        }
        let detail = if coarse { Detail::Near } else { Detail::Exact };
        Some((rect, detail))
    }

    /// Enables or disables overlay updates, returning `true` if existing overlays must now be
    /// cleared.
    pub(super) fn set_lays_over(&mut self, lays_over: bool) -> bool {
        self.lays_over = lays_over;
        !lays_over && !self.overlays.is_empty()
    }

    /// Returns whether it is time to probe that the terminal still holds the base image.
    fn is_check_due(&self, now: Instant) -> bool {
        self.checked_at
            .is_none_or(|last| now.saturating_duration_since(last) >= CHECK_EVERY)
    }

    /// Encodes delete commands for all active overlays.
    pub(super) fn delete_overlays(&mut self, ids: &[ImageId], framing: Framing, out: &mut Vec<u8>) {
        for index in self.overlays.clear() {
            delete(ids[index], framing, out);
        }
    }

    /// Drops local overlay tracking without emitting delete commands.
    pub(super) fn forget_overlays(&mut self) {
        self.overlays.clear().for_each(drop);
    }
}

/// Returns the surface region modified by patching `rect` at `detail`. Coarse patches align to
/// `side x side` blocks so coarse pixels stay grid-aligned across frames.
fn covered(rect: PixelRect, detail: Detail, surface: PixelSize) -> PixelRect {
    let Detail::Coarse(side) = detail else {
        return rect;
    };
    let squares = whole_cells(rect, CellSize::new(side, side));
    let surface = PixelRect::from_size(surface);
    squares.intersection(surface).unwrap_or(rect)
}

/// Invokes `each` for every sub-rectangle of `rect` not covered by `moves`.
fn without(rect: PixelRect, moves: &[(PixelRect, PixelRect)], each: &mut impl FnMut(PixelRect)) {
    let Some((&(cover, _), others)) = moves.split_first() else {
        each(rect);
        return;
    };
    let Some(shared) = rect.intersection(cover) else {
        return without(rect, others, each);
    };
    // Emit the strips above, below, left, and right of the covered intersection.
    let (width, height) = (rect.width, shared.height);
    for part in [
        PixelRect::new(rect.x, rect.y, width, shared.y - rect.y),
        PixelRect::new(
            rect.x,
            shared.bottom(),
            width,
            rect.bottom() - shared.bottom(),
        ),
        PixelRect::new(rect.x, shared.y, shared.x - rect.x, height),
        PixelRect::new(
            shared.right(),
            shared.y,
            rect.right() - shared.right(),
            height,
        ),
    ] {
        if !part.is_empty() {
            without(part, others, each);
        }
    }
}

/// Returns the top-left pixel of `shadow` as a 1x1 inline RGBA payload.
fn first_pixel(shadow: &Shadow) -> Pixels<'_> {
    Pixels::rgba(1, 1, Medium::Inline(&shadow.pixels()[..4]))
}

impl Presenter {
    /// Writes the next inline-link update: a new frame if the surface `changed`, or a refinement
    /// step toward exact fidelity otherwise.
    pub(super) fn write_over_link(
        &mut self,
        link: &mut Link,
        changed: bool,
        out: &mut Vec<u8>,
        now: Instant,
    ) -> Written {
        if changed {
            link.changed_at = Some(self.pause_clock(now));
            return self.write_frame(link, out, now);
        }
        // Motion has stopped, or the terminal lost the image.
        link.quality.reset();
        if self.can_patch(link) {
            let mut tally = Tally::default();
            let budget = self.bytes_in(REFINE_SLICE);
            self.write_refinement(link, budget, out, &mut tally, now);
            if tally.pixels > 0 {
                self.write_check(link, out, now);
                return Written::full(tally);
            }
            // Remaining refinements cannot be patched in place, so send a whole image.
        }
        // Restore full sharpness before upgrading to exact colors.
        let coarse = link.rough.iter().flatten().any(|rough| rough.coarse);
        let detail = if self.shown == Shown::Full && !coarse {
            Detail::Exact
        } else {
            Detail::Near
        };
        let encoded = self.encode_whole(link, detail);
        // If a full-resolution image would stall the link, replace the downscaled image with a
        // full-size coarse image (visually identical) and refine it in slices.
        if link.updates.edits
            && let (Shown::Reduced(_), Layout::Single { size, .. }) = (self.shown, self.layout)
            && self.pace(link).is_long(encoded.wire_len())
        {
            let surface = PixelRect::from_size(self.shadow.size());
            let detail = Detail::Coarse(surface.width.div_ceil(size.width.max(1)));
            let squares = link.encode(&mut self.stager, &self.shadow, surface, detail, true);
            return self.write_whole(link, squares, detail, out, now);
        }
        self.write_whole(link, encoded, detail, out, now)
    }

    /// Writes the final surface state before exit: exact fidelity in a single image. `changed`
    /// indicates whether the surface updated since the last frame.
    pub(super) fn write_last(
        &mut self,
        link: &mut Link,
        changed: bool,
        out: &mut Vec<u8>,
        now: Instant,
    ) -> Written {
        // Patching is smaller than resending a whole image and avoids any blank swap gap, but skip
        // it if a liveness check is due: if the terminal evicted the base image, nobody will be
        // left to recover.
        if !link.updates.edits || !self.can_patch(link) || link.is_check_due(now) {
            let encoded = self.encode_whole(link, Detail::Exact);
            return self.write_whole(link, encoded, Detail::Exact, out, now);
        }
        let mut tally = Tally::default();
        if changed {
            link.find_changes(&self.shadow, self.geometry.cell);
        } else {
            link.find_rough(&self.shadow);
        }
        while !(link.moves.is_empty() && link.patches.is_empty()) {
            let written = self.write_update(link, Detail::Exact, out);
            tally.add(written.pixels, written.payload);
            link.commit(&self.shadow, Detail::Exact, self.pause_clock(now));
            link.find_rough(&self.shadow);
        }
        Written::full(tally)
    }

    /// Returns when the next refinement step is due, if any blocks are not yet exact.
    pub(super) fn refinement_due(&self) -> Option<Instant> {
        let link = self.link.as_ref()?;
        let rough = || link.rough.iter().flatten();
        let oldest = rough().map(|rough| rough.changed).min()?;
        let coarse = rough().filter(|rough| rough.coarse);
        let coarse = coarse.map(|rough| rough.changed).min();
        let due = if link.updates.edits || coarse.is_some() {
            coarse.unwrap_or(oldest) + REFINE_AFTER
        } else {
            // Sending a whole exact-color image stalls subsequent updates for a barely visible
            // difference, so wait proportionally longer.
            let bytes = to_f64(self.shadow.size().area()) * link.densities[1];
            let takes = self.estimates.predict(bytes).unwrap_or(0.0) * STILL_FOR;
            let still_for = Duration::try_from_secs_f64(takes).unwrap_or(REFINE_AFTER);
            oldest.checked_add(still_for.max(REFINE_AFTER))?
        };
        // Avoid refining in the middle of an active animation.
        let changed = link.changed_at.map(|changed| changed + REFINE_AFTER);
        Some(changed.map_or(due, |paused| due.max(paused)) + self.uncounted)
    }

    /// Returns whether the terminal currently holds a full-resolution image that can be patched.
    fn can_patch(&self, link: &Link) -> bool {
        // Overlays require an opaque surface so underlying pixels do not bleed through.
        let hides = !link.lays_over || self.shadow.is_opaque();
        self.shown == Shown::Full && link.can_patch() && hides
    }

    /// Builds a [`Pace`] model from current link estimates and encoding speed.
    fn pace<'a>(&'a self, link: &Link) -> Pace<'a> {
        Pace {
            estimates: &self.estimates,
            encoding: link.encoding,
        }
    }

    /// Estimated bytes transferable in `seconds` at the current link throughput.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a share of a throughput in bytes a second"
    )]
    fn bytes_in(&self, seconds: f64) -> usize {
        const UNKNOWN: f64 = 1e6;
        (self.estimates.throughput().unwrap_or(UNKNOWN) * seconds) as usize
    }

    /// Encodes and writes a new frame, patching the existing image when possible or sending a whole
    /// image.
    fn write_frame(&mut self, link: &mut Link, out: &mut Vec<u8>, now: Instant) -> Written {
        let surface = self.shadow.size().area();
        let cell = self.geometry.cell;
        let patches = self.can_patch(link);
        if patches {
            link.find_changes(&self.shadow, cell);
            let keeps_much = link.keeps_much(surface);
            let suits = if link.updates.edits {
                keeps_much || !link.divides || link.quality.divisor() == 1
            } else {
                keeps_much && link.lay_patches(self.tile_ids.len())
            };
            if suits {
                return self.write_changes(link, out, now);
            }
        }
        let little = self.shadow.dirty_fraction() <= LITTLE;
        // Wait for a full-resolution whole image on small changes rather than blurring the entire
        // surface.
        let worthwhile = little && !link.updates.edits;
        if link.divides && link.quality.is_whole_due(now, little) {
            let after = if link.can_patch() {
                if !patches {
                    link.find_changes(&self.shadow, cell);
                }
                let last = self.last_slot.unwrap_or(now);
                link.changes_after(surface, now.saturating_duration_since(last))
            } else {
                After::All
            };
            let quality = &link.quality;
            if quality.may_return_whole(after, worthwhile, &self.estimates) {
                let encoded = self.encode_whole(link, Detail::Near);
                let (bytes, pace) = (encoded.wire_len(), self.pace(link));
                let quality = &mut link.quality;
                if quality.returns_whole(bytes, after, worthwhile, surface, pace) {
                    return self.write_whole(link, encoded, Detail::Near, out, now);
                }
            }
        }
        let divisor = link.quality.divisor();
        if link.divides && divisor > 1 {
            return self.write_divided(link, divisor, out, now);
        }
        let change = Change {
            pixels: surface,
            divides: if link.divides { surface } else { 0 },
            surface,
            little: worthwhile,
            moving: false,
        };
        let mut frame = link.quality.begin(now, change);
        loop {
            if let Detail::Coarse(divisor) = frame.detail {
                return self.write_divided(link, divisor, out, now);
            }
            let detail = frame.detail;
            let encoded = self.encode_whole(link, detail);
            let (bytes, pace) = (encoded.wire_len(), self.pace(link));
            if link.quality.judge(&mut frame, bytes, pace) != Verdict::Again {
                return self.write_whole(link, encoded, detail, out, now);
            }
        }
    }

    /// Writes the detected changes to the current image at the best detail that fits, or falls back
    /// to a coarse whole image if that is faster.
    fn write_changes(&mut self, link: &mut Link, out: &mut Vec<u8>, now: Instant) -> Written {
        let start = out.len();
        let surface = self.shadow.size().area();
        let pixels = link.patched();
        // When most of the surface changed, a coarse whole image is smaller than patching
        // everything.
        let replaces = link.divides && !link.keeps_much(surface);
        let change = Change {
            pixels,
            divides: if replaces { surface } else { pixels },
            surface,
            little: to_f64(pixels) <= LITTLE * to_f64(surface),
            moving: !link.moves.is_empty(),
        };
        let mut frame = link.quality.begin(now, change);
        // Keep the near-color bytes in `out` in case coarse encoding fails to save enough.
        let mut near = Tally::default();
        let (detail, mut tally) = loop {
            let (detail, from) = (frame.detail, out.len());
            if let Detail::Coarse(divisor) = detail
                && replaces
            {
                out.truncate(start);
                return self.write_divided(link, divisor, out, now);
            }
            let tally = self.write_update(link, detail, out);
            let (bytes, pace) = (out.len() - from, self.pace(link));
            match link.quality.judge(&mut frame, bytes, pace) {
                Verdict::Send => {
                    out.drain(start..from);
                    break (detail, tally);
                }
                Verdict::Keep => {
                    out.truncate(from);
                    break (Detail::Near, near);
                }
                Verdict::Again if detail == Detail::Near => near = tally,
                Verdict::Again => out.truncate(from),
            }
        };
        link.commit(&self.shadow, detail, self.pause_clock(now));
        // Emit the liveness check after the update so it does not alter pixels copied by `moves`.
        self.write_check(link, out, now);
        // Piggyback refinement for idle blocks when spare frame budget remains, since motion
        // elsewhere may continue indefinitely.
        let room = self.bytes_in(self.config.interval().as_secs_f64() * REFINE_SHARE);
        if link.updates.edits
            && let Some(room) = room.checked_sub(out.len() - start)
        {
            self.write_refinement(link, room, out, &mut tally, now);
        }
        Written {
            scale: detail.scale(),
            ..Written::full(tally)
        }
    }

    /// Encodes the full surface at `detail` for [`Presenter::write_whole`].
    fn encode_whole(&mut self, link: &mut Link, detail: Detail) -> Encoded {
        let whole = PixelRect::from_size(self.shadow.size());
        link.encode(&mut self.stager, &self.shadow, whole, detail, false)
    }

    /// Writes a pre-encoded full-size image and updates roughness tracking.
    fn write_whole(
        &mut self,
        link: &mut Link,
        encoded: Encoded,
        detail: Detail,
        out: &mut Vec<u8>,
        now: Instant,
    ) -> Written {
        self.write_image(link, encoded, out, now);
        link.rough.fill((!encoded.exact).then_some(Rough {
            changed: link.changed_at.unwrap_or(self.pause_clock(now)),
            coarse: matches!(detail, Detail::Coarse(_)),
        }));
        self.shown = Shown::Full;
        let mut tally = Tally::default();
        encoded.count(encoded.size.area(), &mut tally);
        Written {
            scale: detail.scale(),
            ..Written::full(tally)
        }
    }

    /// Transmits `encoded` as a new single image over the surface cells and deletes the previous
    /// one.
    fn write_image(&mut self, link: &mut Link, encoded: Encoded, out: &mut Vec<u8>, now: Instant) {
        let which = self.next_image(out);
        link.hidden = false;
        link.checked_at = Some(now);
        transmit(
            self.single_ids[which],
            link.pixels(encoded),
            self.geometry.rect(),
            self.config.placing(),
            out,
        );
        link.delete_overlays(&self.tile_ids, self.config.framing, out);
        self.delete_shown(Some(which), out);
        self.layout = Layout::Single {
            which,
            size: encoded.size,
        };
    }

    /// Writes a downscaled whole-surface image starting at `divisor` (stepping coarser if needed).
    fn write_divided(
        &mut self,
        link: &mut Link,
        divisor: u32,
        out: &mut Vec<u8>,
        now: Instant,
    ) -> Written {
        let surface = PixelRect::from_size(self.shadow.size());
        let mut frame = Frame::divided(now, surface.area(), divisor);
        let (encoded, detail) = loop {
            let detail = frame.detail;
            let encoded = link.encode(&mut self.stager, &self.shadow, surface, detail, false);
            let pace = self.pace(link);
            if link.quality.judge(&mut frame, encoded.wire_len(), pace) != Verdict::Again {
                break (encoded, detail);
            }
        };
        // Overwrite in place when dimensions match, keeping the existing image ID.
        let same = matches!(self.layout, Layout::Single { size, .. } if size == encoded.size);
        if same && self.shown != Shown::Unknown && link.updates.edits {
            self.write_check(link, out, now);
            FrameEdit::root(self.image_id(), link.pixels(encoded), 0, 0)
                .quiet(Quiet::Silent)
                .framing(self.config.framing)
                .encode(out);
        } else {
            self.write_image(link, encoded, out, now);
        }
        link.rough.fill(None);
        // While link speed is unknown, this first frame also serves to measure it. Schedule a
        // sharp frame as soon as the link is measured, skipping the usual pause.
        let measures = self.estimates.throughput().is_none();
        let now = self.pause_clock(now);
        self.shown = Shown::Reduced(if measures { now } else { now + REFINE_AFTER });
        let mut tally = Tally::default();
        encoded.count(encoded.size.area(), &mut tally);
        Written {
            strategy: Strategy::Single,
            tally,
            scale: detail.scale(),
        }
    }

    /// Picks the image ID slot for a new whole image and deletes anything left under that ID.
    ///
    /// Normally this alternates between two IDs so the old image stays visible until the new one
    /// arrives. For images shown through placeholder text, it reuses the same ID in two cases:
    /// when the placeholder text is fixed to that ID, or when the terminal keeps the old image
    /// visible on its own until the replacement is complete.
    fn next_image(&mut self, out: &mut Vec<u8>) -> usize {
        let keeps = match self.config.anchoring {
            Anchoring::Cells => false,
            Anchoring::Text => self.config.atomic,
            Anchoring::FixedText => true,
        };
        let which = match self.layout {
            Layout::Single { which, .. } if keeps => which,
            Layout::Single { which, .. } => 1 - which,
            _ => 0,
        };
        self.make_way(which, out);
        which
    }

    /// Periodically checks that the terminal still holds the base image by writing one pixel (or
    /// re-placing it). A missing image makes the terminal reply with an error.
    fn write_check(&self, link: &mut Link, out: &mut Vec<u8>, now: Instant) {
        if !link.is_check_due(now) {
            return;
        }
        link.checked_at = Some(now);
        let (id, placing) = (self.image_id(), self.config.placing());
        if link.updates.edits {
            FrameEdit::root(id, first_pixel(&self.shadow), 0, 0)
                .quiet(placing.quiet)
                .framing(placing.framing)
                .encode(out);
        } else {
            Put::new(id, place(self.geometry.rect(), placing, out))
                .quiet(placing.quiet)
                .framing(placing.framing)
                .encode(out);
        }
    }

    /// Writes moves and patches at `detail` without committing state yet, in case the encoded size
    /// exceeds budget.
    fn write_update(&mut self, link: &mut Link, detail: Detail, out: &mut Vec<u8>) -> Tally {
        if !link.updates.edits {
            return self.write_overlays(link, detail, out);
        }
        let id = self.image_id();
        let framing = self.config.framing;
        let size = self.shadow.size();
        let compose = |from, to, rect: PixelRect, source: PixelRect, out: &mut Vec<u8>| {
            Compose::new(id, from, to)
                .size(rect.width, rect.height)
                .from(source.x, source.y)
                .to(rect.x, rect.y)
                .overwrite()
                .quiet(Quiet::Silent)
                .framing(framing)
                .encode(out);
        };
        let moves = link.moves.iter().map(|&(rect, _)| rect);
        let patches = link.patches.iter();
        let patches = patches.map(|&(rect, _)| covered(rect, detail, size));
        let parts = moves.chain(patches);
        let all = parts
            .clone()
            .reduce(PixelRect::bounding_union)
            .unwrap_or_default();
        let staged = link.is_staged();
        if staged {
            if link.hidden {
                // Copy the bounding area from `SHOWN` first if the updates do not completely cover
                // it.
                link.region.set_rects(parts, &mut link.scratch);
                if link.region.area() < all.area() {
                    compose(SHOWN, HIDDEN, all, all, out);
                }
            } else {
                // Create the hidden frame as a copy of `SHOWN` (the protocol requires at least one
                // pixel payload).
                FrameEdit::new(id, first_pixel(&self.shadow))
                    .base(SHOWN)
                    .overwrite()
                    .quiet(Quiet::Silent)
                    .framing(framing)
                    .encode(out);
            }
            for &(rect, source) in &link.moves {
                compose(SHOWN, HIDDEN, rect, source, out);
            }
        }
        let frame = if staged { HIDDEN } else { SHOWN };
        let mut tally = Tally::default();
        for index in 0..link.patches.len() {
            let rect = covered(link.patches[index].0, detail, size);
            let exact = self.write_patch(link, (id, frame), rect, detail, out, &mut tally);
            note_exact(link, index, detail, exact);
        }
        if staged {
            compose(HIDDEN, SHOWN, all, all, out);
        }
        tally
    }

    /// Encodes `rect` at `detail` and writes it into `frame` of image `id`, returning whether it
    /// is exact.
    fn write_patch(
        &mut self,
        link: &mut Link,
        (id, frame): (ImageId, NonZeroU32),
        rect: PixelRect,
        detail: Detail,
        out: &mut Vec<u8>,
        tally: &mut Tally,
    ) -> bool {
        let encoded = link.encode(&mut self.stager, &self.shadow, rect, detail, true);
        encoded.count(rect.area(), tally);
        FrameEdit::new(id, link.pixels(encoded))
            .edit(frame)
            .at(rect.x, rect.y)
            .overwrite()
            .quiet(Quiet::Silent)
            .framing(self.config.framing)
            .encode(out);
        encoded.exact
    }

    /// Sends all staged overlays at `detail` before placing them so they appear together, then
    /// deletes the overlays they replace.
    fn write_overlays(&mut self, link: &mut Link, detail: Detail, out: &mut Vec<u8>) -> Tally {
        let placing = self.config.placing();
        let mut tally = Tally::default();
        for index in 0..link.patches.len() {
            let Overlay { index: id, rect } = link.overlays.laid()[index];
            let encoded = link.encode(&mut self.stager, &self.shadow, rect, detail, true);
            encoded.count(rect.area(), &mut tally);
            Transmit::new(self.tile_ids[id], link.pixels(encoded))
                .transient()
                .quiet(placing.quiet)
                .framing(placing.framing)
                .encode(out);
            note_exact(link, index, detail, encoded.exact);
        }
        for &Overlay { index, rect } in link.overlays.laid() {
            let above = i32::try_from(index).unwrap_or(0) + 1;
            let over = Placing {
                z_index: placing.z_index + above,
                ..placing
            };
            let placement = place(self.geometry.cells_over(rect), over, out);
            Put::new(self.tile_ids[index], placement)
                .quiet(placing.quiet)
                .framing(placing.framing)
                .encode(out);
        }
        for index in link.overlays.replaced() {
            delete(self.tile_ids[index], placing.framing, out);
        }
        tally
    }

    /// Refines idle rough blocks up to roughly `budget` bytes (always refining at least one block
    /// if any is due and patchable).
    fn write_refinement(
        &mut self,
        link: &mut Link,
        budget: usize,
        out: &mut Vec<u8>,
        tally: &mut Tally,
        now: Instant,
    ) {
        let start = out.len();
        for _ in 0..MAX_PATCHES {
            let room = budget.saturating_sub(out.len() - start);
            if out.len() > start && room == 0 {
                break;
            }
            let Some((rect, detail)) = link.due(&self.shadow, room, self.pause_clock(now)) else {
                break;
            };
            let exact = if link.updates.edits {
                self.write_patch(link, (self.image_id(), SHOWN), rect, detail, out, tally)
            } else {
                link.patches.clear();
                let patch = whole_cells(rect, self.geometry.cell);
                link.patches.push((patch, true));
                // Exact-color upgrades use a whole image rather than stacking overlays across the
                // whole surface.
                if detail == Detail::Exact || !link.lay_patches(self.tile_ids.len()) {
                    break;
                }
                let written = self.write_overlays(link, detail, out);
                tally.add(written.pixels, written.payload);
                link.overlays.commit();
                link.patches[0].1
            };
            for index in self.shadow.grid().block_indices(rect) {
                let rough = &mut link.rough[index];
                *rough = rough.filter(|_| !exact).map(|rough| Rough {
                    coarse: false,
                    ..rough
                });
            }
        }
    }
}

/// Records whether patch `index` encoded losslessly. Coarse attempts leave the full-resolution
/// exactness intact in case [`Verdict::Keep`] sends the near-color encoding.
fn note_exact(link: &mut Link, index: usize, detail: Detail, exact: bool) {
    if !matches!(detail, Detail::Coarse(_)) {
        link.patches[index].1 = exact;
    }
}

/// Returns the wire size in bytes of `len` payload bytes after base64 encoding and chunk framing.
pub(super) fn wire_len(len: usize) -> usize {
    let encoded = base64::encoded_len(len);
    encoded + encoded.div_ceil(CHUNK_LEN) * CHUNK_FRAMING
}
