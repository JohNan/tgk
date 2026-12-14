//! Per-surface presentation engine: converts rendered frames into Kitty graphics commands.
//!
//! Incoming frames enter via [`Presenter::submit`], which records their damage and replaces any
//! unsent pending frame. [`Presenter::present`] refines damage against the shadow buffer, picks
//! a layout strategy, and writes escape sequences into an output batch. The caller appends a
//! fence and later calls [`Presenter::on_fence`] to release flow-control credit and update
//! throughput estimates.
//!
//! ## Strategies
//!
//! - **Single**: One image covers the surface. Over shared memory or temp files, updates replace
//!   it atomically under the same ID (`a=T`). Inline updates patch dirty rectangles with
//!   root-frame edits (`a=f`); size or format changes double-buffer onto a second ID so chunked
//!   uploads never flash blank.
//! - **Tiled**: A grid of cell-aligned ~256 px tiles placed side by side; only dirty tiles are
//!   re-uploaded inside a synchronized update. Used when localized changes keep dirty tiles
//!   below the tiling threshold.
//!
//! ## Flow control & dynamic resolution
//!
//! Each surface allows 1–2 frames in flight, paced to the display refresh rate, with a timeout
//! that recovers from dropped fences by redrawing. When the terminal or link cannot keep up at
//! native resolution, dynamic resolution downscales frames from the shadow buffer and sharpens
//! back to 1:1 once motion stops (after 120 ms idle or a low-damage frame).

#[cfg(test)]
mod conformance;
mod flow;
mod scale;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::fmt;
use std::ops::Range;
use std::time::{Duration, Instant};

use tgk_core::kernel::Downscaler;
use tgk_core::{
    CellPos, CellRect, CellSize, FrameHandle, GridSize, PixelFormat, PixelRect, PixelSize, Region,
    RegionScratch,
};
use tgk_protocol::base64;
use tgk_protocol::kitty::{
    CHUNK_LEN, Delete, FrameEdit, ImageId, Placement, PlacementId, Quiet, Transmit,
};
use tgk_protocol::reply::GraphicsReply;
use tgk_protocol::sequence::{self, Framing};

use self::flow::Credits;
pub(crate) use self::flow::Estimates;
pub use self::scale::Preference;
pub(crate) use self::scale::{DEFAULT_MIN_SCALE, ScaleConfig};
use self::scale::{FrameCost, REFINE_AFTER, Scaler};
use crate::app::ColorCorrection;
use crate::ids::IdAllocator;
use crate::shadow::Shadow;
use crate::transport::{
    FAST_COMPRESSION, SMALL_COMPRESSION, Staged, Stager, Transport, TransportError,
};

/// Upper bound for one non-inline graphics command (cursor move + shm/file path + parameters).
const COMMAND_BYTES: usize = 384;

/// Per-chunk escape-sequence overhead for inline payloads.
const CHUNK_FRAMING: usize = 32;

/// Maximum dirty rectangles patched per inline frame before merging.
const MAX_PATCHES: usize = 4;

/// Estimated throughput (bytes/sec) below which inline mode switches to [`SMALL_COMPRESSION`].
/// Empirically, the break-even point is ~10.5 MB/s for pages/charts and ~6.9 MB/s for photos.
const SMALL_COMPRESSION_BELOW: f64 = 8e6;

/// Skip stronger compression when frames already compress worse than 90% of raw size.
const COMPRESSIBLE_BELOW: f64 = 0.9;

/// Consecutive low-damage frames required before switching from single-image to tiled layout
/// (avoids paying a full tile-grid upload for an isolated small update).
const TILE_AFTER: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Geometry {
    pub(crate) origin: CellPos,
    pub(crate) cells: GridSize,
    pub(crate) cell: CellSize,
}

impl Geometry {
    pub(crate) fn of(rect: CellRect, cell: CellSize) -> Self {
        Self {
            origin: rect.pos(),
            cells: rect.size(),
            cell,
        }
    }

    pub(crate) fn size(&self) -> PixelSize {
        self.cells.to_pixels(self.cell)
    }

    pub(crate) fn rect(&self) -> CellRect {
        CellRect::new(self.origin, self.cells)
    }

    pub(crate) fn row_below(&self) -> u16 {
        self.origin.row.saturating_add(self.cells.rows)
    }

    /// Rounds `target` pixels to the nearest non-zero whole number of cells on each axis.
    fn tile(&self, target: u32) -> PixelSize {
        let cells = |cell: u32| (target + cell / 2) / cell.max(1);
        PixelSize::new(
            self.cell.width_px * cells(self.cell.width_px).max(1),
            self.cell.height_px * cells(self.cell.height_px).max(1),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Config {
    pub(crate) transport: Transport,
    pub(crate) tile_size: u32,
    pub(crate) tiling_threshold: f64,
    pub(crate) synchronized: bool,
    pub(crate) z_index: i32,
    pub(crate) max_fps: f64,
    pub(crate) credits: Option<usize>,
    pub(crate) fence_timeout: Duration,
    pub(crate) scale: ScaleConfig,
    pub(crate) anchoring: Anchoring,
    /// When `false` (embedded surfaces without terminal reply access), frames are paced by a
    /// fixed byte budget instead of DA1 fences.
    pub(crate) acknowledged: bool,
    pub(crate) framing: Framing,
    /// Resolved color correction mode (never `ColorCorrection::Auto`).
    pub(crate) color_correction: ColorCorrection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Anchoring {
    /// Positioned directly at terminal grid cells.
    Cells,
    /// Displayed via Unicode placeholder text that the app can rewrite when the image ID swaps.
    Text,
    /// Displayed via fixed Unicode placeholder text (embedded or scrollback-inline): the image
    /// ID stays constant and dynamic resolution is disabled.
    FixedText,
}

impl Anchoring {
    pub(crate) fn is_text(self) -> bool {
        self != Self::Cells
    }
}

/// Minimum source pixels per worker thread when downscaling (~512K pixels).
const DOWNSCALE_BAND_PIXELS: u64 = 1 << 19;

pub(crate) const DEFAULT_MAX_FPS: f64 = 60.0;
pub(crate) const DEFAULT_TILE_SIZE: u32 = 256;
pub(crate) const DEFAULT_TILING_THRESHOLD: f64 = 0.4;

impl Default for Config {
    fn default() -> Self {
        Self {
            transport: Transport::SharedMemory,
            tile_size: DEFAULT_TILE_SIZE,
            tiling_threshold: DEFAULT_TILING_THRESHOLD,
            synchronized: true,
            z_index: 0,
            max_fps: DEFAULT_MAX_FPS,
            credits: None,
            fence_timeout: Duration::from_secs(2),
            scale: ScaleConfig::default(),
            anchoring: Anchoring::Cells,
            acknowledged: true,
            framing: Framing::Direct,
            color_correction: ColorCorrection::Off,
        }
    }
}

impl Config {
    /// The interval between updates at the most updates per second.
    fn interval(&self) -> Duration {
        frame_interval(self.max_fps)
    }

    /// How images are placed and what the terminal answers.
    fn placing(&self) -> Placing {
        Placing {
            z_index: self.z_index,
            virtual_placement: self.anchoring.is_text(),
            framing: self.framing,
            quiet: if self.acknowledged {
                Quiet::ErrorsOnly
            } else {
                Quiet::Silent
            },
        }
    }
}

/// Conservative open-loop pacing rate (20 MB/s) for unacknowledged surfaces (safe even over tmux).
const OPEN_LOOP_RATE: f64 = 20e6;

#[derive(Debug, Clone, Copy)]
struct Placing {
    z_index: i32,
    virtual_placement: bool,
    framing: Framing,
    quiet: Quiet,
}

/// Strategy used to arrange a surface's pixels in Kitty graphics images.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Strategy {
    /// One full-surface image, replaced wholesale or patched in place.
    Single,
    /// Grid of cell-aligned tiles where only dirty tiles are re-uploaded.
    Tiled,
}

impl Strategy {
    /// Lowercase strategy name (`"single"` or `"tiled"`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Tiled => "tiled",
        }
    }
}

impl fmt::Display for Strategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    Nothing,
    Single {
        which: usize,
        size: PixelSize,
        rgb: bool,
    },
    Tiled,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Sent {
    pub(crate) seq: u64,
    pub(crate) bytes: usize,
    pub(crate) strategy: Strategy,
    pub(crate) pixels: u64,
    pub(crate) fenced: bool,
    pub(crate) payload: usize,
    pub(crate) scale: f64,
}

#[derive(Debug, Clone, Copy, Default)]
struct Tally {
    pixels: u64,
    raw: usize,
    payload: usize,
}

impl Tally {
    fn add(&mut self, pixels: u64, bpp: usize, staged: &Staged<'_>) {
        self.pixels += pixels;
        self.raw += usize::try_from(pixels)
            .unwrap_or(usize::MAX)
            .saturating_mul(bpp);
        self.payload += staged.data_len();
    }
}

#[derive(Debug, Clone)]
struct InFlight {
    seq: u64,
    sent_at: Instant,
    bytes: usize,
    payload: usize,
    raw: usize,
    objects: Range<u64>,
    /// Timestamp when the writer finished flushing this batch; fence timeouts start here.
    written_at: Option<Instant>,
    scaled: bool,
    /// Timed out or unacknowledged: no longer consumes credit, retained only to match late replies
    /// or release transport objects.
    lost: bool,
}

/// Error returned when presenting a frame fails.
#[derive(Debug)]
#[non_exhaustive]
pub enum PresentError {
    /// Staging pixel data through the active transport failed.
    Transport(TransportError),
}

impl fmt::Display for PresentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for PresentError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(error) => Some(error),
        }
    }
}

impl From<TransportError> for PresentError {
    fn from(error: TransportError) -> Self {
        Self::Transport(error)
    }
}

#[derive(Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent presentation state flags (has_content, unsent, exact, intact)"
)]
pub(crate) struct Presenter {
    geometry: Geometry,
    config: Config,
    stager: Stager,
    shadow: Shadow,
    /// Two alternating image IDs used when recreating a single image inline without blanking.
    single_ids: [ImageId; 2],
    /// Previous virtual-placement image ID kept alive until the caller reprints placeholder text.
    lingering: Option<usize>,
    tile_ids: Vec<ImageId>,
    layout: Layout,
    small_damage: u32,
    pending: Option<FrameHandle>,
    /// Terminal matches `shadow` at full resolution (no full redraw or refinement needed).
    exact: bool,
    /// Terminal currently holds the images recorded in `layout` (safe to patch in place).
    intact: bool,
    /// Deadline to sharpen a downscaled frame back to 1:1 resolution.
    refine_at: Option<Instant>,
    unsent: bool,
    has_content: bool,
    in_flight: VecDeque<InFlight>,
    credits: Credits,
    estimates: Estimates,
    /// Ideal cadence slot of the last frame so slight wakeup jitter does not drift the FPS.
    last_slot: Option<Instant>,
    last_answer: Option<Instant>,
    next_seq: u64,
    scaler: Scaler,
    downscaler: Option<Downscaler>,
    patches: Region,
    simplified: Region,
    region_scratch: RegionScratch,
}

impl Presenter {
    /// A presenter for a surface of `geometry`, staging pixel data with `stager` and taking
    /// image ids from `ids`.
    pub(crate) fn new(
        geometry: Geometry,
        config: Config,
        stager: Stager,
        ids: &mut IdAllocator,
    ) -> Self {
        let shadow = Shadow::new(
            geometry.size(),
            geometry.tile(config.tile_size),
            config.color_correction.conversion(),
        );
        let tile_ids = (0..shadow.grid().tile_count())
            .map(|_| ids.allocate())
            .collect();
        let mut presenter = Self {
            geometry,
            config,
            stager,
            shadow,
            single_ids: [ids.allocate(), ids.allocate()],
            lingering: None,
            tile_ids,
            layout: Layout::Nothing,
            small_damage: 0,
            pending: None,
            exact: false,
            intact: false,
            refine_at: None,
            unsent: false,
            has_content: false,
            in_flight: VecDeque::with_capacity(8),
            credits: Credits::new(config.credits),
            estimates: Estimates::default(),
            last_slot: None,
            last_answer: None,
            next_seq: 1,
            scaler: Scaler::new(config.scale),
            downscaler: None,
            patches: Region::new(),
            simplified: Region::new(),
            region_scratch: RegionScratch::default(),
        };
        presenter.prime_patches();
        presenter
    }

    /// Pre-sizes inline patch regions for worst-case checkerboard damage so steady-state
    /// patching performs zero heap allocations.
    fn prime_patches(&mut self) {
        if self.stager.transport() != Transport::Inline {
            return;
        }
        let grid = self.shadow.grid();
        for alternate in [false, true] {
            self.patches
                .set_rects(grid.blocks(alternate), &mut self.region_scratch);
        }
        self.patches
            .simplify_into(MAX_PATCHES, &mut self.simplified, &mut self.region_scratch);
    }

    /// The surface's geometry.
    pub(crate) fn geometry(&self) -> Geometry {
        self.geometry
    }

    /// Whether placeholder text shows the surface's images.
    pub(crate) fn shows_text(&self) -> bool {
        self.config.anchoring.is_text()
    }

    /// How pixel data reaches the terminal.
    #[cfg(test)]
    pub(crate) fn transport(&self) -> Transport {
        self.stager.transport()
    }

    /// The id of the surface's single image, the one its placeholder text names: the image
    /// shown, or the one the next presentation creates.
    pub(crate) fn image_id(&self) -> ImageId {
        match self.layout {
            Layout::Single { which, .. } => self.single_ids[which],
            _ => self.single_ids[0],
        }
    }

    /// Whether `id` is one of this surface's images.
    pub(crate) fn owns(&self, id: ImageId) -> bool {
        self.single_ids.contains(&id) || self.tile_ids.contains(&id)
    }

    /// Takes `frame` as the next to present. Its damage is marked at once, so that when a
    /// newer frame replaces it before it is sent, which drops it and returns its buffer to the
    /// renderer, the damage of both is refined.
    pub(crate) fn submit(&mut self, frame: FrameHandle) {
        for rect in frame.damage().rects() {
            self.shadow.mark(rect);
        }
        self.pending = Some(frame);
    }

    /// Whether a submitted frame is waiting to present.
    pub(crate) fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Whether there is something to present, now or later: a new frame, a redraw of what the
    /// terminal lost, or the refinement of a downscaled picture.
    pub(crate) fn has_work(&self) -> bool {
        self.pending.is_some() || (!self.exact && self.has_content)
    }

    /// When the work is due: at once, or when a downscaled picture is to be refined.
    fn work_due(&self, now: Instant) -> Option<Instant> {
        if self.pending.is_some() {
            Some(now)
        } else if let Some(refine_at) = self.refine_at {
            Some(refine_at)
        } else {
            (!self.exact && self.has_content).then_some(now)
        }
    }

    /// The bytes a frame of this surface can need in its batch: a command for every tile and
    /// for the single image's own, and inline the whole surface uncompressed, which no payload
    /// exceeds.
    pub(crate) fn batch_len(&self) -> usize {
        let mut len = (self.tile_ids.len() + 2) * COMMAND_BYTES;
        if self.stager.transport() == Transport::Inline {
            let encoded = base64::encoded_len(area_len(self.shadow.size(), 4));
            len += encoded + encoded.div_ceil(CHUNK_LEN) * CHUNK_FRAMING;
        }
        len
    }

    /// The most frames this surface may ever have in flight.
    pub(crate) fn max_in_flight(&self) -> usize {
        self.credits.max()
    }

    /// Whether a frame may be sent: a credit is free. While dynamic resolution probes a link
    /// not known yet, frames go one at a time, so that each one's round trip is its own.
    pub(crate) fn has_credit(&self) -> bool {
        let credits = if self.scaler.is_probing() {
            1
        } else {
            self.credits.get()
        };
        self.in_flight() < credits
    }

    /// Frames in flight whose fences are still expected.
    pub(crate) fn in_flight(&self) -> usize {
        self.in_flight.iter().filter(|frame| !frame.lost).count()
    }

    /// When the presenter should next present: when it has work and a credit, as soon as the
    /// display-rate cap allows, and at the earliest `now`. `None` while it waits for a fence or
    /// has nothing to do.
    pub(crate) fn next_present(&self, now: Instant) -> Option<Instant> {
        if !self.has_credit() {
            return None;
        }
        let due = self.work_due(now)?;
        let allowed = self
            .last_slot
            .map_or(now, |slot| slot + self.pacing_interval());
        Some(due.max(allowed).max(now))
    }

    /// The least time from one frame's slot to the next: the display-rate cap's interval, and
    /// without fences, the time the last frame takes at the byte budget.
    fn pacing_interval(&self) -> Duration {
        let interval = self.config.interval();
        if !self.config.acknowledged
            && let Some(frame) = self.in_flight.back()
        {
            #[expect(
                clippy::cast_precision_loss,
                reason = "pacing needs no exact byte count"
            )]
            let transfer = frame.payload as f64 / OPEN_LOOP_RATE;
            return interval.max(Duration::from_secs_f64(transfer));
        }
        interval
    }

    /// Frame `seq` has been written to the terminal whole, at `now`: its fence can be answered
    /// from now on, and is overdue a while after.
    pub(crate) fn on_written(&mut self, seq: u64, now: Instant) {
        if let Some(frame) = self.in_flight.iter_mut().find(|frame| frame.seq == seq) {
            frame.written_at.get_or_insert(now);
        }
    }

    /// When the oldest fence still expected becomes overdue, counting from when its frame was
    /// written, or without fences, when the oldest frame's objects are due to be released. A
    /// frame still being written, as over a slow link, has no deadline yet, and neither have
    /// the frames after it.
    pub(crate) fn fence_deadline(&self) -> Option<Instant> {
        if !self.config.acknowledged {
            let frame = self.in_flight.front()?;
            return Some(frame.sent_at + self.config.fence_timeout);
        }
        let frame = self.in_flight.iter().find(|frame| !frame.lost)?;
        Some(frame.written_at? + self.fence_timeout(frame.payload))
    }

    /// How long the fence of a frame of `payload` bytes may take: the configured timeout, or
    /// four times the predicted time if that is longer, as on a slow link.
    fn fence_timeout(&self, payload: usize) -> Duration {
        #[expect(
            clippy::cast_precision_loss,
            reason = "a prediction needs no exact byte count"
        )]
        let predicted = self.estimates.predict(payload as f64).unwrap_or(0.0);
        Duration::try_from_secs_f64(predicted * 4.0)
            .unwrap_or(Duration::MAX)
            .max(self.config.fence_timeout)
    }

    /// Declares the fences overdue at `now` lost: their credits return, and the surface is
    /// redrawn in full, since the terminal may have dropped what they followed. A lost frame
    /// stays queued, so that a late answer is still matched with it, and learned from.
    pub(crate) fn on_deadline(&mut self, now: Instant) {
        if !self.config.acknowledged {
            // Frames nobody acknowledges: their objects go once the terminal has had time.
            while let Some(frame) = self.in_flight.front() {
                if now < frame.sent_at + self.config.fence_timeout {
                    break;
                }
                let frame = self.in_flight.pop_front().expect("a frame");
                self.stager.release(frame.objects);
            }
            return;
        }
        let mut lost = false;
        for index in 0..self.in_flight.len() {
            let frame = &self.in_flight[index];
            let Some(written) = frame.written_at else {
                continue;
            };
            if frame.lost || now < written + self.fence_timeout(frame.payload) {
                continue;
            }
            warn!(
                "frame {} ({} bytes, {} payload bytes) timed out after {:.1} s; redrawing surface",
                frame.seq,
                frame.bytes,
                frame.payload,
                (now - written).as_secs_f64()
            );
            self.in_flight[index].lost = true;
            lost = true;
        }
        if lost {
            self.forget_images();
        }
    }

    /// The estimates of how fast the terminal takes frames.
    #[cfg(test)]
    pub(crate) fn estimates(&self) -> &Estimates {
        &self.estimates
    }

    /// The frames that may be in flight.
    pub(crate) fn credits(&self) -> usize {
        self.credits.get()
    }

    /// The scale frames go at: 1, or less while dynamic resolution reduces it.
    #[cfg(test)]
    pub(crate) fn scale(&self) -> f64 {
        self.scaler.scale()
    }

    /// How many times dynamic resolution has changed the scale.
    #[cfg(test)]
    pub(crate) fn scale_changes(&self) -> u64 {
        self.scaler.changes()
    }

    /// Writes the commands that bring the terminal up to date into `out`: the pending frame,
    /// or a redraw of the shadow if the terminal lost the picture. Returns what was written,
    /// or `None` when nothing needed to be.
    ///
    /// # Errors
    ///
    /// When staging pixel data fails. The presenter then redraws in full next time.
    pub(crate) fn present(
        &mut self,
        out: &mut Vec<u8>,
        now: Instant,
    ) -> Result<Option<Sent>, PresentError> {
        let fresh = self.pending.is_some();
        if let Some(frame) = self.pending.take() {
            self.shadow.refine(frame.view());
            // The pixels are in the shadow: dropping the frame gives the renderer its buffer.
            self.has_content = true;
            self.unsent |= self.shadow.is_dirty();
        } else if self.refine_at.is_some_and(|refine_at| now < refine_at) {
            return Ok(None);
        }
        if !self.has_content || (self.exact && !self.unsent) {
            return Ok(None);
        }
        let scale = self.choose_scale(fresh, now);
        let level = self.compression_level();
        self.stager.set_compression_level(level);
        let sent = self.send(out, now, scale, |presenter, out| {
            if scale < 1.0 {
                presenter
                    .write_scaled(scale, out)
                    .map(|tally| (Strategy::Single, tally))
            } else {
                presenter.write(out)
            }
        })?;
        self.unsent = false;
        self.refine_at = (scale < 1.0).then(|| now + REFINE_AFTER);
        Ok(Some(sent))
    }

    /// The zlib level inline data goes at: the fastest, unless the estimates know the link to
    /// be slow and the surface's frames to compress.
    fn compression_level(&self) -> u8 {
        let slow = self
            .estimates
            .throughput()
            .is_some_and(|throughput| throughput < SMALL_COMPRESSION_BELOW);
        if slow && self.estimates.compression() < COMPRESSIBLE_BELOW {
            SMALL_COMPRESSION
        } else {
            FAST_COMPRESSION
        }
    }

    /// Writes a frame into `out` with `write` and records it as in flight. On failure nothing
    /// of the frame stays in `out`, its objects are released, and the next frame redraws
    /// everything.
    fn send(
        &mut self,
        out: &mut Vec<u8>,
        now: Instant,
        scale: f64,
        write: impl FnOnce(&mut Self, &mut Vec<u8>) -> Result<(Strategy, Tally), PresentError>,
    ) -> Result<Sent, PresentError> {
        let start = out.len();
        // A batch grows at once to what any frame of this surface needs, and never again.
        out.reserve(self.batch_len());
        let first_object = self.stager.mark();
        let result = write(self, out);
        let objects = first_object..self.stager.mark();
        let (strategy, tally) = match result {
            Ok(written) => written,
            Err(error) => {
                out.truncate(start);
                self.stager.release(objects);
                self.forget_images();
                return Err(error);
            }
        };
        let seq = self.next_seq;
        self.next_seq += 1;
        let bytes = out.len() - start;
        self.last_slot = Some(next_slot(self.last_slot, self.pacing_interval(), now));
        self.in_flight.push_back(InFlight {
            seq,
            sent_at: now,
            bytes,
            payload: tally.payload,
            raw: tally.raw,
            objects,
            written_at: None,
            scaled: scale < 1.0,
            // Without fences a frame holds no credit; its objects go after the timeout.
            lost: !self.config.acknowledged,
        });
        Ok(Sent {
            seq,
            bytes,
            strategy,
            pixels: tally.pixels,
            fenced: self.config.acknowledged,
            payload: tally.payload,
            scale,
        })
    }

    /// The scale to send at: chosen by the controller for a new frame, full resolution to
    /// refine a downscaled picture, and the current scale to redraw a lost one.
    fn choose_scale(&mut self, fresh: bool, now: Instant) -> f64 {
        let scaled = self.refine_at.is_some();
        let small = self.shadow.dirty_tile_fraction() <= self.config.tiling_threshold;
        if !fresh || (scaled && small) {
            // No new frame: motion has stopped, or a lost picture is redrawn as it was. A new
            // frame with little damage ends the motion too.
            if scaled {
                self.scaler.reset();
            }
            return self.scaler.scale();
        }
        let size = self.shadow.size();
        let inline = self.stager.transport() == Transport::Inline;
        let bpp = if inline && self.shadow.is_opaque() {
            3.0
        } else {
            4.0
        };
        #[expect(
            clippy::cast_precision_loss,
            reason = "predictions need no exact pixel counts"
        )]
        let bytes = size.area() as f64 * bpp;
        // Scaled frames, their detail averaged, compress less well than full ones.
        let image = bytes * self.estimates.compression_of(true);
        let damage = self.shadow.dirty_fraction();
        // What this frame costs at full resolution: patches of the damage inline, the dirty
        // tiles when they would be used, else the whole image.
        let share = if inline {
            damage
        } else if small {
            self.shadow.dirty_tile_fraction()
        } else {
            1.0
        };
        let cost = FrameCost {
            full: bytes * self.estimates.compression_of(false) * share,
            image,
            damage,
        };
        // Inline data crosses a link of unknown speed, which may be slow.
        self.scaler
            .choose(now, cost, &self.estimates, self.config.interval(), inline)
    }

    /// Writes the surface as one image downscaled by `scale`, placed over its cells.
    fn write_scaled(&mut self, scale: f64, out: &mut Vec<u8>) -> Result<Tally, PresentError> {
        let full = self.shadow.size();
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a scale below 1 of a pixel count is a smaller pixel count"
        )]
        let scaled = |length: u32| ((f64::from(length) * scale).round() as u32).clamp(1, length);
        let size = PixelSize::new(scaled(full.width), scaled(full.height));
        if self
            .downscaler
            .as_ref()
            .is_none_or(|downscaler| downscaler.dst_size() != size || downscaler.src_size() != full)
        {
            self.downscaler = Some(Downscaler::new(full, size));
        }
        let inline = self.stager.transport() == Transport::Inline;
        let opaque = self.shadow.is_opaque();
        let rgb = inline && opaque;
        let format = if rgb {
            PixelFormat::Rgb8
        } else {
            PixelFormat::Rgba8
        };
        let bpp = format.bytes_per_pixel();
        // An image that can be overwritten in place keeps its id; otherwise the image is
        // replaced, or re-created under its other id.
        let patch = self.reusable_single(size, rgb);
        let which = patch.unwrap_or_else(|| self.next_single(inline));
        if patch.is_none() {
            self.make_way(which, out);
        }
        let placing = self.config.placing();
        let origin = self.geometry.origin;
        let (shadow, downscaler) = (&self.shadow, &mut self.downscaler);
        // A large picture is shrunk on several threads at once.
        let bands = tgk_core::parallel::share(full.area(), DOWNSCALE_BAND_PIXELS);
        let staged = self.stager.stage(area_len(size, bpp), true, |bytes| {
            if let Some(downscaler) = downscaler {
                downscaler.run_in_bands(shadow.pixels(), bytes, format, opaque, bands);
            }
        })?;
        let mut tally = Tally::default();
        tally.add(size.area(), bpp, &staged);
        let id = self.single_ids[which];
        if patch.is_some() {
            FrameEdit::root(id, staged.pixels(size, rgb), 0, 0)
                .quiet(placing.quiet)
                .framing(placing.framing)
                .encode(out);
        } else {
            transmit(
                id,
                size,
                rgb,
                &staged,
                origin,
                self.geometry.cells,
                placing,
                out,
            );
            self.delete_shown(Some(which), out);
        }
        if patch.is_none() {
            self.intact = true;
        }
        self.layout = Layout::Single { which, size, rgb };
        // The picture is an approximation until it is refined.
        self.exact = false;
        Ok(tally)
    }

    /// The single image to overwrite in place with a picture of `size`, in RGB if `rgb`: inline,
    /// the image shown if it has that size and format, as a new one would only replace it.
    fn reusable_single(&self, size: PixelSize, rgb: bool) -> Option<usize> {
        match self.layout {
            Layout::Single {
                which,
                size: shown,
                rgb: shown_rgb,
            } if self.intact
                && self.stager.transport() == Transport::Inline
                && shown == size
                && shown_rgb == rgb =>
            {
                Some(which)
            }
            _ => None,
        }
    }

    /// The single-image id a new image takes: inline the other one, so that the old picture
    /// stays until the new one is complete; otherwise the same one, which a single command
    /// replaces — and always the same for a fixed image, whose placeholder text names it.
    fn next_single(&self, inline: bool) -> usize {
        match self.layout {
            Layout::Single { which, .. }
                if inline && self.config.anchoring != Anchoring::FixedText =>
            {
                1 - which
            }
            Layout::Single { which, .. } => which,
            _ => 0,
        }
    }

    /// Deletes the image left under single id `which`, if any, so that the next transmission
    /// under it creates the image afresh.
    fn make_way(&mut self, which: usize, out: &mut Vec<u8>) {
        if self.lingering == Some(which) {
            self.lingering = None;
            delete(self.single_ids[which], self.config.framing, out);
        }
    }

    /// Writes the commands that delete the images shown, all but single image `keep` if
    /// there is one to keep. A virtual placement's image that another replaces stays,
    /// lingering, as its placeholder text names it until the application writes the text for
    /// the new one.
    fn delete_shown(&mut self, keep: Option<usize>, out: &mut Vec<u8>) {
        match self.layout {
            Layout::Single { which, .. } if Some(which) != keep => {
                if keep.is_some() && self.config.anchoring.is_text() {
                    self.lingering = Some(which);
                } else {
                    delete(self.single_ids[which], self.config.framing, out);
                }
            }
            Layout::Tiled => {
                for &id in &self.tile_ids {
                    delete(id, self.config.framing, out);
                }
            }
            _ => {}
        }
    }

    /// Writes the commands for the shadow's changes; returns the strategy and what was sent.
    fn write(&mut self, out: &mut Vec<u8>) -> Result<(Strategy, Tally), PresentError> {
        let small = self.shadow.dirty_tile_fraction() <= self.config.tiling_threshold;
        self.small_damage = if small { self.small_damage + 1 } else { 0 };
        let tiles_suit = self.stager.transport().can_tile()
            && !self.config.anchoring.is_text()
            && self.shadow.grid().tile_count() > 1;
        let tiled = tiles_suit
            && small
            && (self.layout == Layout::Tiled
                || self.small_damage >= TILE_AFTER
                || self.layout == Layout::Nothing);
        if tiled {
            self.write_tiles(out).map(|tally| (Strategy::Tiled, tally))
        } else {
            self.write_single(out)
                .map(|tally| (Strategy::Single, tally))
        }
    }

    /// Writes the tiles that changed, or all of them when the terminal does not have them.
    fn write_tiles(&mut self, out: &mut Vec<u8>) -> Result<Tally, PresentError> {
        let all = !self.exact || self.layout != Layout::Tiled;
        if self.config.synchronized {
            sequence::begin_synchronized_update(out);
        }
        let mut tally = Tally::default();
        for index in 0..self.tile_ids.len() {
            if !all && !self.shadow.dirty_tiles().contains(index) {
                continue;
            }
            let rect = self.shadow.grid().tile(index);
            let at = self.cell_of(rect);
            let cells = GridSize::new(
                cells_in(rect.width, self.geometry.cell.width_px),
                cells_in(rect.height, self.geometry.cell.height_px),
            );
            let placing = self.config.placing();
            let staged = self
                .stager
                .stage(area_len(rect.size(), 4), false, |bytes| {
                    self.shadow.copy_rect(rect, false, bytes);
                })?;
            tally.add(rect.area(), 4, &staged);
            transmit(
                self.tile_ids[index],
                rect.size(),
                false,
                &staged,
                at,
                cells,
                placing,
                out,
            );
        }
        if let Layout::Single { which, .. } = self.layout {
            delete(self.single_ids[which], self.config.framing, out);
        }
        if self.config.synchronized {
            sequence::end_synchronized_update(out);
        }
        self.layout = Layout::Tiled;
        self.exact = true;
        self.intact = true;
        Ok(tally)
    }

    /// Writes the surface as one image: replaced whole, patched, or re-created.
    fn write_single(&mut self, out: &mut Vec<u8>) -> Result<Tally, PresentError> {
        let size = self.shadow.size();
        let inline = self.stager.transport() == Transport::Inline;
        // Bytes on the wire dominate inline, so opaque frames go as RGB there.
        let rgb = inline && self.shadow.is_opaque();
        if self.exact
            && let Some(which) = self.reusable_single(size, rgb)
        {
            return self.write_patches(self.single_ids[which], rgb, out);
        }
        let which = self.next_single(inline);
        self.make_way(which, out);
        let placing = self.config.placing();
        let origin = self.geometry.origin;
        let bpp = if rgb {
            PixelFormat::Rgb8
        } else {
            PixelFormat::Rgba8
        }
        .bytes_per_pixel();
        let staged = self.stager.stage(area_len(size, bpp), true, |bytes| {
            self.shadow
                .copy_rect(PixelRect::from_size(size), rgb, bytes);
        })?;
        let mut tally = Tally::default();
        tally.add(size.area(), bpp, &staged);
        transmit(
            self.single_ids[which],
            size,
            rgb,
            &staged,
            origin,
            self.geometry.cells,
            placing,
            out,
        );
        self.delete_shown(Some(which), out);
        self.layout = Layout::Single { which, size, rgb };
        self.exact = true;
        self.intact = true;
        Ok(tally)
    }

    /// Patches the changed rectangles into image `id` with root-frame edits.
    fn write_patches(
        &mut self,
        id: ImageId,
        rgb: bool,
        out: &mut Vec<u8>,
    ) -> Result<Tally, PresentError> {
        self.patches
            .set_rects(self.shadow.dirty_blocks(), &mut self.region_scratch);
        let patches = if self.patches.len() > MAX_PATCHES {
            self.patches
                .simplify_into(MAX_PATCHES, &mut self.simplified, &mut self.region_scratch);
            &self.simplified
        } else {
            &self.patches
        };
        let bpp = if rgb { 3 } else { 4 };
        let placing = self.config.placing();
        let mut tally = Tally::default();
        for rect in patches.rects() {
            let staged = self
                .stager
                .stage(area_len(rect.size(), bpp), true, |bytes| {
                    self.shadow.copy_rect(rect, rgb, bytes);
                })?;
            tally.add(rect.area(), bpp, &staged);
            let data = staged.pixels(rect.size(), rgb);
            FrameEdit::root(id, data, rect.x, rect.y)
                .quiet(placing.quiet)
                .framing(placing.framing)
                .encode(out);
        }
        Ok(tally)
    }

    /// The screen cell where `rect` of the surface starts.
    fn cell_of(&self, rect: PixelRect) -> CellPos {
        let origin = self.geometry.origin;
        CellPos::new(
            origin
                .col
                .saturating_add(cells_in(rect.x, self.geometry.cell.width_px)),
            origin
                .row
                .saturating_add(cells_in(rect.y, self.geometry.cell.height_px)),
        )
    }

    /// The fence of frame `seq` was answered at `now`: the terminal has processed it. Removes
    /// what the terminal left of its objects, learns from its round trip, and returns its
    /// credit if it still holds one. Returns the round trip. A frame taken as lost and
    /// answered late teaches the most: how slow the terminal or the link is.
    pub(crate) fn on_fence(&mut self, seq: u64, now: Instant) -> Option<Duration> {
        let mut answered = None;
        // Fences are answered in order, so the frame is the oldest in flight.
        while let Some(frame) = self.in_flight.front() {
            if frame.seq > seq {
                break;
            }
            let frame = self.in_flight.pop_front().expect("a frame in flight");
            self.stager.release(frame.objects);
            if frame.seq == seq && self.config.acknowledged {
                let rtt = now.saturating_duration_since(frame.sent_at);
                // The frame's own cost: from when the terminal could start on it, after the
                // frame before it was done, to its answer.
                let started = self
                    .last_answer
                    .map_or(frame.sent_at, |last| last.max(frame.sent_at));
                let service = now.saturating_duration_since(started);
                self.estimates
                    .record(frame.payload, frame.raw, service, frame.scaled);
                self.estimates.note_round_trip(rtt);
                if let Some(smoothed) = self.estimates.round_trip() {
                    self.credits.update(smoothed, self.config.interval());
                }
                answered = Some(rtt);
            }
        }
        self.last_answer = Some(now);
        answered
    }

    /// The terminal reported an error for one of this surface's images: what it shows is not
    /// known any more, so the next frame redraws everything.
    pub(crate) fn on_error(&mut self, reply: &GraphicsReply) {
        warn!(
            "terminal rejected graphics command for image {}: {}; redrawing surface",
            reply.image.map_or(0, ImageId::get),
            reply
                .outcome
                .as_ref()
                .err()
                .map_or_else(String::new, ToString::to_string)
        );
        self.forget_images();
    }

    /// Takes what the terminal shows of the surface to be unknown: the next presentation sends
    /// everything again. The surface's images may or may not still exist; sending them again
    /// replaces those that do.
    pub(crate) fn forget_images(&mut self) {
        self.exact = false;
        self.intact = false;
    }

    /// Takes the terminal to have none of the surface's images, as after entering the alternate
    /// screen or deleting them: the next presentation creates them afresh.
    pub(crate) fn images_gone(&mut self) {
        self.exact = false;
        self.layout = Layout::Nothing;
        self.lingering = None;
    }

    /// Moves the surface to `origin`, the same size: deletes its images (writing the commands
    /// into `out`), which are where it was, and keeps its picture and the frame waiting, which
    /// the next presentation shows where it is. A virtual placement's image stays: it shows
    /// wherever its placeholder text is, which whoever prints it moves.
    pub(crate) fn move_to(&mut self, origin: CellPos, out: &mut Vec<u8>) {
        if !self.config.anchoring.is_text() {
            self.delete_images(out);
        }
        self.geometry.origin = origin;
    }

    /// Gives the surface a new geometry: deletes its images (writing the commands into `out`),
    /// starts a transparent shadow of the new size, and drops the pending frame, which has the
    /// old size. What the presenter learned of the terminal stays.
    pub(crate) fn resize(&mut self, geometry: Geometry, ids: &mut IdAllocator, out: &mut Vec<u8>) {
        self.delete_images(out);
        self.geometry = geometry;
        self.shadow = Shadow::new(
            geometry.size(),
            geometry.tile(self.config.tile_size),
            self.config.color_correction.conversion(),
        );
        let tiles = self.shadow.grid().tile_count();
        self.tile_ids.truncate(tiles);
        while self.tile_ids.len() < tiles {
            self.tile_ids.push(ids.allocate());
        }
        self.pending = None;
        self.has_content = false;
        self.unsent = false;
        self.refine_at = None;
        self.small_damage = 0;
        self.downscaler = None;
        self.scaler.reset();
        self.prime_patches();
    }

    /// Leaves the picture as one full-resolution image, which a surface that stays in the
    /// scrollback needs: writes the image into `out` unless the terminal already shows exactly
    /// that. Returns what was written.
    ///
    /// # Errors
    ///
    /// When staging pixel data fails.
    pub(crate) fn consolidate(
        &mut self,
        out: &mut Vec<u8>,
        now: Instant,
    ) -> Result<Option<Sent>, PresentError> {
        if let Some(frame) = self.pending.take() {
            self.shadow.refine(frame.view());
            self.has_content = true;
            self.unsent |= self.shadow.is_dirty();
        }
        let single =
            matches!(self.layout, Layout::Single { size, .. } if size == self.shadow.size());
        if !self.has_content || (single && self.exact && !self.unsent) {
            return Ok(None);
        }
        self.scaler.reset();
        self.refine_at = None;
        self.exact = false;
        let sent = self.send(out, now, 1.0, |presenter, out| {
            presenter
                .write_single(out)
                .map(|tally| (Strategy::Single, tally))
        })?;
        self.unsent = false;
        Ok(Some(sent))
    }

    /// Writes the commands that delete the surface's images into `out`, and forgets them.
    pub(crate) fn delete_images(&mut self, out: &mut Vec<u8>) {
        self.delete_shown(None, out);
        if let Some(which) = self.lingering.take() {
            delete(self.single_ids[which], self.config.framing, out);
        }
        self.layout = Layout::Nothing;
        self.exact = false;
    }

    /// Releases every frame in flight and its objects: the surface is ending, or its fences
    /// will never be answered.
    pub(crate) fn abandon_in_flight(&mut self) {
        while let Some(frame) = self.in_flight.pop_front() {
            self.stager.release(frame.objects);
        }
    }

    /// Ends the surface: abandons what is in flight and removes the transport's directory.
    pub(crate) fn finish(&mut self) {
        self.pending = None;
        self.abandon_in_flight();
        self.stager.finish();
    }

    /// The oldest frame in flight: its sequence number, when it was sent and its size.
    #[cfg(test)]
    pub(crate) fn oldest_in_flight(&self) -> Option<(u64, Instant, usize)> {
        self.in_flight
            .front()
            .map(|frame| (frame.seq, frame.sent_at, frame.bytes))
    }
}

/// The interval between frames at `max_fps` frames per second.
pub(crate) fn frame_interval(max_fps: f64) -> Duration {
    Duration::try_from_secs_f64(1.0 / max_fps).unwrap_or(Duration::ZERO)
}

/// Cadence slot for an update at `now`. Advances `last` by `interval` when `now` is less than
/// one interval late, keeping the rate steady; otherwise starts the cadence at `now`.
pub(crate) fn next_slot(last: Option<Instant>, interval: Duration, now: Instant) -> Instant {
    match last {
        Some(slot) if now < slot + interval * 2 => slot + interval,
        _ => now,
    }
}

/// The bytes of `size` pixels of `bpp` bytes each.
fn area_len(size: PixelSize, bpp: usize) -> usize {
    usize::try_from(size.area()).expect("a surface fits in memory") * bpp
}

/// How many cells of `cell` pixels `pixels` spans: tiles are whole cells.
fn cells_in(pixels: u32, cell: u32) -> u16 {
    u16::try_from(pixels / cell.max(1)).unwrap_or(u16::MAX)
}

/// Transmits image `id` and places it over `cells` from cell `at`, leaving the cursor there; or,
/// for a virtual placement, wherever its placeholder text appears.
#[expect(
    clippy::too_many_arguments,
    reason = "the parts of one command, each a plain value"
)]
fn transmit(
    id: ImageId,
    size: PixelSize,
    rgb: bool,
    staged: &Staged<'_>,
    at: CellPos,
    cells: GridSize,
    placing: Placing,
    out: &mut Vec<u8>,
) {
    let placement = Placement::new()
        .id(PlacementId::ONE)
        .cells(u32::from(cells.cols), u32::from(cells.rows));
    let placement = if placing.virtual_placement {
        placement.virtual_placement()
    } else {
        sequence::cursor_to(out, at.col, at.row);
        placement.keep_cursor().z_index(placing.z_index)
    };
    Transmit::new(id, staged.pixels(size, rgb))
        .display(placement)
        .transient()
        .quiet(placing.quiet)
        .framing(placing.framing)
        .encode(out);
}

/// Deletes image `id` and frees its data.
fn delete(id: ImageId, framing: Framing, out: &mut Vec<u8>) {
    Delete::image(id)
        .free()
        .quiet(Quiet::Silent)
        .framing(framing)
        .encode(out);
}
