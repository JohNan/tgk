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
//!   it atomically under the same ID (`a=T`). Inline updates use whatever crosses a [link]
//!   fastest: in-terminal copies and patches (`a=c`, `a=f`) where the terminal supports them, or
//!   whole images under alternating IDs so chunked uploads never flash blank.
//! - **Tiled**: A grid of cell-aligned ~256 px tiles placed side by side; only dirty tiles are
//!   re-uploaded inside a synchronized update. Used when localized changes keep dirty tiles
//!   below the tiling threshold.
//!
//! ## Flow control & dynamic resolution
//!
//! Local surfaces allow 1–2 frames in flight, paced to the display refresh rate, with a timeout
//! that recovers from dropped fences by redrawing. Inline surfaces may sit across a network round
//! trip, so they are paced by link throughput instead: each frame leaves just as the link finishes
//! the previous one, keeping enough frames in flight to fill the round trip. Motion stays as smooth
//! as on a local terminal, without outdated frames piling up.
//!
//! When the terminal or link cannot keep up at native resolution, dynamic resolution downscales
//! frames from the shadow buffer and sharpens back to 1:1 once motion stops (after 120 ms idle
//! or a low-damage frame). Resolution is chosen locally from a [predicted frame cost](scale), and
//! over a link from the frame's actual [encoded size](quality).

#[cfg(test)]
mod conformance;
mod flow;
mod link;
mod motion;
mod overlay;
mod quality;
mod scale;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::fmt;
use std::ops::Range;
use std::time::{Duration, Instant};

use tgk_core::kernel::Downscaler;
use tgk_core::{
    CellPos, CellRect, CellSize, FrameHandle, GridSize, PixelFormat, PixelRect, PixelSize,
};
use tgk_protocol::kitty::{
    Delete, FrameEdit, ImageId, Pixels, Placement, PlacementId, Quiet, Transmit,
};
use tgk_protocol::reply::GraphicsReply;
use tgk_protocol::sequence::{self, Framing};
use tgk_term::ImageUpdates;

use self::flow::{Credits, MOST_UNMEASURED, Window};
pub(crate) use self::flow::{Estimates, MAX_IN_FLIGHT};
use self::link::{Link, wire_len};
use self::overlay::MOST_OVERLAYS;
pub use self::scale::Preference;
pub(crate) use self::scale::{DEFAULT_MIN_SCALE, ScaleConfig};
use self::scale::{FrameCost, REFINE_AFTER, Scaler};
use crate::app::ColorCorrection;
use crate::ids::IdAllocator;
use crate::shadow::Shadow;
use crate::transport::{Stager, Transport, TransportError};

/// Upper bound for one non-inline graphics command (cursor move + shm/file path + parameters).
const COMMAND_BYTES: usize = 384;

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

    /// Converts a cell-aligned pixel `rect` on the surface into screen cell coordinates.
    fn cells_over(&self, rect: PixelRect) -> CellRect {
        let cells =
            |pixels: u32, cell: u32| u16::try_from(pixels / cell.max(1)).unwrap_or(u16::MAX);
        let (width, height) = (self.cell.width_px, self.cell.height_px);
        let origin = CellPos::new(
            self.origin.col.saturating_add(cells(rect.x, width)),
            self.origin.row.saturating_add(cells(rect.y, height)),
        );
        let size = GridSize::new(cells(rect.width, width), cells(rect.height, height));
        CellRect::new(origin, size)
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
#[expect(
    clippy::struct_excessive_bools,
    reason = "each bool is an independent trait of the terminal or the surface"
)]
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
    /// Inline image update capabilities supported by the terminal (patches, copies, PNG).
    pub(crate) updates: ImageUpdates,
    /// True if the terminal keeps showing an existing image until a replacement with the same ID
    /// finishes transmitting.
    pub(crate) atomic: bool,
    /// True if uploads can carry the transient hint (`N=1`).
    pub(crate) transient: bool,
    /// True if partial edits need the extra keys of [`FrameEdit::for_old_kitty`].
    pub(crate) old_kitty: bool,
    /// True when nothing sits between this surface and terminal text, allowing small inline
    /// updates to be drawn as overlays when in-place edits are unavailable.
    pub(crate) overlays: bool,
    pub(crate) framing: Framing,
    /// Resolved color correction mode (never `ColorCorrection::Auto`).
    pub(crate) color_correction: ColorCorrection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Anchoring {
    /// Positioned directly at terminal grid cells.
    Cells,
    /// Displayed via Unicode placeholder text that the app can rewrite when the image ID swaps
    /// (rewriting placeholders costs roughly as much as a small image).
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
            updates: ImageUpdates::ALL,
            atomic: false,
            transient: true,
            old_kitty: false,
            overlays: false,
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

    /// Returns whether the surface uses link-paced pipelining (inline frames with terminal
    /// acknowledgments).
    fn is_pipelined(&self) -> bool {
        self.acknowledged && self.transport == Transport::Inline
    }

    /// Returns whether the number of frames in flight follows the link (up to [`MAX_IN_FLIGHT`]).
    ///
    /// When `false`, it is limited by credits instead.
    fn has_window(&self) -> bool {
        self.is_pipelined() && self.credits.is_none()
    }

    /// Returns the highest number of frames that can be in flight at once.
    fn max_in_flight(&self) -> usize {
        if self.has_window() {
            MAX_IN_FLIGHT
        } else {
            Credits::new(self.credits).max()
        }
    }

    /// Returns whether small inline updates are drawn as separate [overlays](overlay) on top of
    /// the base image.
    fn lays_over(&self) -> bool {
        self.overlays
            && self.transport == Transport::Inline
            && self.anchoring == Anchoring::Cells
            && self.updates.png
            && !self.updates.edits
    }

    /// Writes a partial `edit` with the framing and keys the terminal needs.
    fn write_edit(&self, edit: FrameEdit<'_>, quiet: Quiet, out: &mut Vec<u8>) {
        let edit = edit.quiet(quiet).framing(self.framing);
        if self.old_kitty {
            edit.for_old_kitty().encode(out);
        } else {
            edit.encode(out);
        }
    }

    /// Builds placement parameters and reply quietness for graphics commands.
    ///
    /// Over an inline link, commands use either `Quiet::Normal` or `Quiet::Silent`, never
    /// `Quiet::ErrorsOnly`. Herdr runs some graphics commands in its window rather than the
    /// process that answers queries; if a command might report an error, that process waits for
    /// the window before answering the frame's fence, stalling up to 100 ms when nothing fails.
    fn placing(&self) -> Placing {
        // Shift negative z-indices down so overlays stacked above the base image still stay below
        // text.
        let room = if self.lays_over() && self.z_index < 0 {
            i32::from(MOST_OVERLAYS)
        } else {
            0
        };
        Placing {
            z_index: self.z_index.saturating_sub(room),
            virtual_placement: self.anchoring.is_text(),
            framing: self.framing,
            transient: self.transient,
            quiet: match self.transport {
                _ if !self.acknowledged => Quiet::Silent,
                Transport::Inline => Quiet::Normal,
                Transport::SharedMemory | Transport::TempFile => Quiet::ErrorsOnly,
            },
        }
    }
}

/// Conservative open-loop pacing rate (20 MB/s) for unacknowledged surfaces (safe even over tmux).
const OPEN_LOOP_RATE: f64 = 20e6;

/// Minimum timeout before declaring an unanswered frame lost on an inline link. Retransmissions
/// and Wi-Fi roaming can stall for seconds without dropping data, and redrawing early would only
/// add to the backlog.
const LINK_TIMEOUT: Duration = Duration::from_secs(10);

/// Head start before the link is predicted to go idle so jitter finishing a frame early does not
/// leave the link waiting for the next encode.
const LEAD: Duration = Duration::from_millis(10);

/// Fraction of encoding time that counts as a pause in motion.
///
/// Kept small because no new frame can arrive during encoding, yet non-zero so idle content still
/// sharpens while another surface or region keeps the encoder busy.
const BUSY_SHARE: f64 = 0.1;

/// Exponential smoothing weight for per-frame encoding and preparation time.
const PREPARATION_WEIGHT: f64 = 0.2;

#[derive(Debug, Clone, Copy)]
struct Placing {
    z_index: i32,
    virtual_placement: bool,
    framing: Framing,
    transient: bool,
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
    Single { which: usize, size: PixelSize },
    Tiled,
}

/// Current display state of the surface in the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    /// Terminal contents cannot be relied on; the full surface must be resent.
    Unknown,
    /// Last frame was sent at reduced resolution; sharpen at this
    /// [pause-clock](Presenter::pause_clock) deadline if no new frame arrives.
    Reduced(Instant),
    /// Last frame is displayed at full resolution (on a link, some blocks may still need
    /// [refinement](Presenter::refinement_due)).
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Sent {
    pub(crate) seq: u64,
    pub(crate) bytes: usize,
    pub(crate) strategy: Strategy,
    pub(crate) pixels: u64,
    pub(crate) fenced: bool,
    /// True when the frame begins with an opening query answered once the terminal reaches it.
    pub(crate) opened: bool,
    pub(crate) payload: usize,
    pub(crate) scale: f64,
}

#[derive(Debug, Clone, Copy, Default)]
struct Tally {
    pixels: u64,
    payload: usize,
}

impl Tally {
    fn add(&mut self, pixels: u64, payload: usize) {
        self.pixels += pixels;
        self.payload += payload;
    }
}

/// Summary of commands written for a single frame update.
#[derive(Debug, Clone, Copy)]
struct Written {
    strategy: Strategy,
    tally: Tally,
    scale: f64,
}

impl Written {
    /// Shorthand for a full-resolution `Strategy::Single` update.
    fn full(tally: Tally) -> Self {
        Self {
            strategy: Strategy::Single,
            tally,
            scale: 1.0,
        }
    }
}

#[derive(Debug, Clone)]
struct InFlight {
    seq: u64,
    sent_at: Instant,
    bytes: usize,
    payload: usize,
    objects: Range<u64>,
    /// Timestamp when the writer finished flushing this batch; fence timeouts start here.
    written_at: Option<Instant>,
    /// Timestamp when the terminal answered the frame's opening query.
    reached_at: Option<Instant>,
    /// True if no other frames were in flight when sent, so arrival reflects unqueued link
    /// latency.
    alone: bool,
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
    shown: Shown,
    /// True once at least one frame has been copied into `shadow`.
    has_content: bool,
    in_flight: VecDeque<InFlight>,
    credits: Credits,
    window: Window,
    estimates: Estimates,
    /// Cumulative encoding time excluded from pauses (how far the
    /// [pause clock](Presenter::pause_clock) lags behind real time).
    uncounted: Duration,
    /// Smoothed time spent encoding a frame before handing its bytes to the writer.
    preparation: Duration,
    /// Ideal cadence slot of the last frame so slight wakeup jitter does not drift the FPS.
    last_slot: Option<Instant>,
    last_answer: Option<Instant>,
    next_seq: u64,
    scaler: Scaler,
    downscaler: Option<Downscaler>,
    /// Inline link presentation state, present only for `Transport::Inline`.
    link: Option<Link>,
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
        let mut shadow = Shadow::new(
            geometry.size(),
            geometry.tile(config.tile_size),
            config.color_correction.conversion(),
        );
        let link = (config.transport == Transport::Inline).then(|| Link::new(&config, &mut shadow));
        let tile_ids = (0..shadow.grid().tile_count())
            .map(|_| ids.allocate())
            .collect();
        let estimates = if config.is_pipelined() {
            Estimates::of_link()
        } else {
            Estimates::default()
        };
        Self {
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
            shown: Shown::Unknown,
            has_content: false,
            in_flight: VecDeque::with_capacity(config.max_in_flight()),
            credits: Credits::new(config.credits),
            window: Window::default(),
            estimates,
            uncounted: Duration::ZERO,
            preparation: Duration::ZERO,
            last_slot: None,
            last_answer: None,
            next_seq: 1,
            scaler: Scaler::new(config.scale),
            downscaler: None,
            link,
        }
    }

    /// The surface's geometry.
    pub(crate) fn geometry(&self) -> Geometry {
        self.geometry
    }

    /// Whether placeholder text shows the surface's images.
    pub(crate) fn shows_text(&self) -> bool {
        self.config.anchoring.is_text()
    }

    /// Enables or disables drawing small inline updates as overlays. Disable while another surface
    /// sits above this one so overlays do not cover it.
    pub(crate) fn allow_overlays(&mut self, allowed: bool) {
        let z_index = self.config.placing().z_index;
        self.config.overlays = allowed;
        let lays_over = self.config.lays_over();
        if let Some(link) = &mut self.link {
            let some_go = link.set_lays_over(lays_over);
            // Redraw if existing overlays must be cleared or the base image's z-index shifted.
            if some_go || self.config.placing().z_index != z_index {
                self.forget_images();
            }
        }
    }

    /// How pixel data reaches the terminal.
    pub(crate) fn transport(&self) -> Transport {
        self.config.transport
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

    /// Returns whether there is work to present now or later (a new frame, a redraw, or a pending
    /// refinement).
    pub(crate) fn has_work(&self) -> bool {
        // Only presence matters here, not the specific timestamp.
        self.work_due(Instant::now()).is_some()
    }

    /// Returns when the next presentation step is due (immediately, or at the next refinement
    /// deadline).
    fn work_due(&self, now: Instant) -> Option<Instant> {
        if self.pending.is_some() {
            return Some(now);
        }
        match self.shown {
            _ if !self.has_content => None,
            Shown::Unknown => Some(now),
            Shown::Reduced(refine_at) => Some(refine_at + self.uncounted),
            Shown::Full => self.refinement_due(),
        }
    }

    /// The bytes a frame of this surface can need in its batch: a command for every tile and
    /// for the single image's own, and inline the whole surface uncompressed, which no payload
    /// exceeds.
    pub(crate) fn batch_len(&self) -> usize {
        let mut len = (self.tile_ids.len() + 2) * COMMAND_BYTES;
        if self.link.is_some() {
            len += wire_len(area_len(self.shadow.size(), 4));
        }
        len
    }

    /// Maximum number of batches the writer may queue for this surface at once (all in-flight
    /// frames locally, or up to two on a link where earlier frames are already in transit).
    pub(crate) fn max_queued(&self) -> usize {
        self.credits.max()
    }

    /// Returns the highest number of frames this surface can have in flight at once.
    pub(crate) fn max_in_flight(&self) -> usize {
        self.config.max_in_flight()
    }

    /// Byte count used for throughput estimates: full wire bytes over a link, or pixel payload
    /// bytes for local transports.
    fn cost(&self, frame: &InFlight) -> usize {
        if self.config.is_pipelined() {
            frame.bytes
        } else {
            frame.payload
        }
    }

    /// Returns whether another frame may be sent.
    ///
    /// Sending is capped by both the frames in flight and the frames still held by the writer.
    /// When the terminal or connection stops taking data, extra frames would only sit in line and
    /// go stale before leaving. Holding off lets us send the newest picture as soon as room opens.
    pub(crate) fn has_credit(&self) -> bool {
        let held = |frame: &&InFlight| !frame.lost && frame.written_at.is_none();
        let queued = self.in_flight.iter().filter(held).count();
        self.in_flight() < self.credits() && queued < self.max_queued()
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
        // Start encoding early enough for bytes to be ready just as the link becomes idle.
        let clear = self
            .link_free_at()
            .and_then(|free| free.checked_sub(self.preparation + LEAD))
            .unwrap_or(now);
        Some(due.max(allowed).max(clear).max(now))
    }

    /// Predicts when the link will finish carrying all in-flight frames so the next frame arrives
    /// without queuing. Returns `None` if link timing is unknown or pacing is not link-based.
    fn link_free_at(&self) -> Option<Instant> {
        if !self.config.is_pipelined() {
            return None;
        }
        let latency = self.estimates.latency()?;
        // Shift terminal replies back by one round trip to map them onto the sender's clock.
        let caused = |at: Instant| at.checked_sub(latency).unwrap_or(at);
        let mut free = self.last_answer.map(caused);
        for frame in self.in_flight.iter().filter(|frame| !frame.lost) {
            let start = match frame.reached_at {
                Some(at) => {
                    let opening = self.estimates.opening(frame.bytes);
                    caused(at.checked_sub(opening).unwrap_or(at))
                }
                None => free.map_or(frame.sent_at, |free| free.max(frame.sent_at)),
            };
            let takes = self.estimates.predict(to_f64(self.cost(frame) as u64))?;
            free = start.checked_add(Duration::try_from_secs_f64(takes).ok()?);
        }
        free
    }

    /// The least time from one frame's slot to the next: the display-rate cap's interval, and
    /// without fences, the time the last frame takes at the byte budget.
    fn pacing_interval(&self) -> Duration {
        let interval = self.config.interval();
        if !self.config.acknowledged
            && let Some(frame) = self.in_flight.back()
        {
            let transfer = to_f64(frame.payload as u64) / OPEN_LOOP_RATE;
            return interval.max(Duration::from_secs_f64(transfer));
        }
        interval
    }

    /// Records when frame `seq` finished encoding and was handed to the writer. On a link,
    /// transfer timing and quality timers start from this point.
    pub(crate) fn on_submitted(&mut self, seq: u64, at: Instant) {
        let Some(frame) = self.in_flight.back_mut().filter(|frame| frame.seq == seq) else {
            return;
        };
        let started = frame.sent_at;
        let prepared = at.saturating_duration_since(started);
        if let Some(link) = &mut self.link {
            link.quality.on_encoded(started, at);
        }
        if self.config.is_pipelined() {
            frame.sent_at = at;
            self.preparation = self.preparation.mul_f64(1.0 - PREPARATION_WEIGHT)
                + prepared.mul_f64(PREPARATION_WEIGHT);
        }
    }

    /// Records `busy` spent encoding frames on any surface. Most of that time is excluded from
    /// motion pauses (see [`BUSY_SHARE`]).
    pub(crate) fn on_busy(&mut self, busy: Duration) {
        self.uncounted += busy.mul_f64(1.0 - BUSY_SHARE);
    }

    /// Maps real time `now` onto the pause clock, which barely advances during encoding so slow
    /// encoding does not trigger premature refinement.
    fn pause_clock(&self, now: Instant) -> Instant {
        now.checked_sub(self.uncounted).unwrap_or(now)
    }

    /// Records when the terminal answered frame `seq`'s opening query, updating latency and window
    /// estimates.
    pub(crate) fn on_reached(&mut self, seq: u64, at: Instant) {
        let Some(frame) = self.in_flight.iter_mut().find(|frame| frame.seq == seq) else {
            return;
        };
        frame.reached_at = Some(at);
        let after = at.saturating_duration_since(frame.sent_at);
        self.estimates.note_arrival(frame.bytes, after, frame.alone);
        if let Some(latency) = self.estimates.latency() {
            let opening = self.estimates.opening(frame.bytes);
            let wait = after.saturating_sub(latency + opening);
            self.window.note_wait(seq, self.next_seq - 1, wait);
        }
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
        Some(frame.written_at? + self.fence_timeout(frame))
    }

    /// Maximum wait for `frame`'s fence: at least the configured timeout (or `LINK_TIMEOUT` on a
    /// link), extended to 4x the predicted transfer time on slow links.
    fn fence_timeout(&self, frame: &InFlight) -> Duration {
        let least = if self.config.is_pipelined() {
            LINK_TIMEOUT.max(self.config.fence_timeout)
        } else {
            self.config.fence_timeout
        };
        let predicted = self.estimates.predict(to_f64(self.cost(frame) as u64));
        let predicted = predicted.unwrap_or(0.0);
        Duration::try_from_secs_f64(predicted * 4.0)
            .unwrap_or(Duration::MAX)
            .max(least)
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
            if frame.lost || now < written + self.fence_timeout(frame) {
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
        if !self.config.has_window() {
            return self.credits.get();
        }
        let Some(latency) = self.estimates.latency() else {
            return 1;
        };
        let on_their_way = self.in_flight.iter().filter(|frame| !frame.lost);
        let bytes: usize = on_their_way.map(|frame| frame.bytes).sum();
        if self.estimates.throughput().is_none() && bytes >= MOST_UNMEASURED {
            return 1;
        }
        self.window.get(latency, self.config.interval())
    }

    /// The scale frames go at: 1, or less while dynamic resolution reduces it.
    #[cfg(test)]
    pub(crate) fn scale(&self) -> f64 {
        self.link.as_ref().map_or(self.scaler.scale(), |link| {
            1.0 / f64::from(link.quality.divisor())
        })
    }

    /// How many times dynamic resolution has changed the scale.
    #[cfg(test)]
    pub(crate) fn scale_changes(&self) -> u64 {
        let link = self.link.as_ref().map(|link| link.quality.changes());
        link.unwrap_or(self.scaler.changes())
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
        let fresh = self.take_pending();
        let changed = fresh && self.shadow.is_dirty();
        // A no-op frame ends downscaled motion immediately on local transports, but not on a link
        // where refining mid-stream is too expensive.
        let ends = fresh && self.link.is_none() && matches!(self.shown, Shown::Reduced(_));
        let due = self.work_due(now).is_some_and(|at| at <= now);
        if !changed && !ends && !due {
            return Ok(None);
        }
        let sent = self.send(out, now, |presenter, link, out| match link {
            Some(link) => Ok(presenter.write_over_link(link, changed, out, now)),
            None => presenter.write_locally(fresh, out, now),
        })?;
        Ok(Some(sent))
    }

    /// Applies any pending frame to `shadow` (releasing its buffer back to the renderer) and
    /// returns whether a frame was pending.
    fn take_pending(&mut self) -> bool {
        let Some(frame) = self.pending.take() else {
            return false;
        };
        self.shadow.refine(frame.view());
        self.has_content = true;
        true
    }

    /// Encodes and writes an update for a local (shared-memory or temp-file) transport.
    fn write_locally(
        &mut self,
        fresh: bool,
        out: &mut Vec<u8>,
        now: Instant,
    ) -> Result<Written, PresentError> {
        let scale = self.choose_scale(fresh, now);
        if scale < 1.0 {
            self.write_single(scale, out, now)
        } else {
            self.write(out, now)
        }
    }

    /// Writes a frame into `out` with `write` and records it as in flight. On failure nothing
    /// of the frame stays in `out`, its objects are released, and the next frame redraws
    /// everything.
    fn send(
        &mut self,
        out: &mut Vec<u8>,
        now: Instant,
        write: impl FnOnce(&mut Self, Option<&mut Link>, &mut Vec<u8>) -> Result<Written, PresentError>,
    ) -> Result<Sent, PresentError> {
        let start = out.len();
        // A batch grows at once to what any frame of this surface needs, and never again.
        out.reserve(self.batch_len());
        let opened = self.config.is_pipelined();
        let alone = self.in_flight() == 0;
        if opened {
            self.config
                .framing
                .write(out, sequence::query_device_attributes);
        }
        let first_object = self.stager.mark();
        let mut link = self.link.take();
        let result = write(self, link.as_mut(), out);
        self.link = link;
        let objects = first_object..self.stager.mark();
        let Written {
            strategy,
            tally,
            scale,
        } = match result {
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
            objects,
            written_at: None,
            reached_at: None,
            alone,
            // Without fences a frame holds no credit; its objects go after the timeout.
            lost: !self.config.acknowledged,
        });
        Ok(Sent {
            seq,
            bytes,
            strategy,
            pixels: tally.pixels,
            fenced: self.config.acknowledged,
            opened,
            payload: tally.payload,
            scale,
        })
    }

    /// The scale to send at: chosen by the controller for a new frame, full resolution to
    /// refine a downscaled picture, and the current scale to redraw a lost one.
    fn choose_scale(&mut self, fresh: bool, now: Instant) -> f64 {
        let scaled = matches!(self.shown, Shown::Reduced(_));
        let small = self.shadow.dirty_tile_fraction() <= self.config.tiling_threshold;
        if !fresh || (scaled && small) {
            // No new frame: motion has stopped, or a lost picture is redrawn as it was. A new
            // frame with little damage ends the motion too.
            if scaled {
                self.scaler.reset();
            }
            return self.scaler.scale();
        }
        let image = to_f64(self.shadow.size().area()) * 4.0;
        // What this frame costs at full resolution: the dirty tiles when they would be used, else
        // the whole image.
        let share = if small {
            self.shadow.dirty_tile_fraction()
        } else {
            1.0
        };
        let cost = FrameCost {
            full: image * share,
            image,
            damage: self.shadow.dirty_fraction(),
        };
        let interval = self.config.interval();
        self.scaler.choose(now, cost, &self.estimates, interval)
    }

    /// Writes the surface as a single image at `scale`, replacing the currently displayed image.
    fn write_single(
        &mut self,
        scale: f64,
        out: &mut Vec<u8>,
        now: Instant,
    ) -> Result<Written, PresentError> {
        let full = self.shadow.size();
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a scale up to 1 of a pixel count is no larger pixel count"
        )]
        let scaled = |length: u32| ((f64::from(length) * scale).round() as u32).clamp(1, length);
        let size = PixelSize::new(scaled(full.width), scaled(full.height));
        let fits = |known: &Downscaler| known.dst_size() == size && known.src_size() == full;
        if size != full && !self.downscaler.as_ref().is_some_and(fits) {
            self.downscaler = Some(Downscaler::new(full, size));
        }
        // Local transports replace the image atomically under the same ID in a single command.
        let which = match self.layout {
            Layout::Single { which, .. } => which,
            _ => 0,
        };
        self.make_way(which, out);
        let (shadow, downscaler) = (&self.shadow, &mut self.downscaler);
        let staged = self
            .stager
            .stage(area_len(size, 4), |bytes| match downscaler {
                Some(downscaler) if size != full => {
                    // A large picture is shrunk on several threads at once.
                    let bands = tgk_core::parallel::share(full.area(), DOWNSCALE_BAND_PIXELS);
                    let (pixels, opaque) = (shadow.pixels(), shadow.is_opaque());
                    downscaler.run_in_bands(pixels, bytes, PixelFormat::Rgba8, opaque, bands);
                }
                _ => shadow.copy_rect(PixelRect::from_size(full), bytes),
            })?;
        let mut tally = Tally::default();
        tally.add(size.area(), staged.data_len());
        let pixels = staged.pixels(size);
        let (cells, placing) = (self.geometry.rect(), self.config.placing());
        transmit(self.single_ids[which], pixels, cells, placing, out);
        self.delete_shown(Some(which), out);
        self.layout = Layout::Single { which, size };
        self.shown = if size == full {
            Shown::Full
        } else {
            Shown::Reduced(self.pause_clock(now) + REFINE_AFTER)
        };
        Ok(Written {
            strategy: Strategy::Single,
            tally,
            scale,
        })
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

    /// Writes the commands for the shadow's changes at full resolution.
    fn write(&mut self, out: &mut Vec<u8>, now: Instant) -> Result<Written, PresentError> {
        let small = self.shadow.dirty_tile_fraction() <= self.config.tiling_threshold;
        self.small_damage = if small { self.small_damage + 1 } else { 0 };
        let tiles_suit = self.config.transport.can_tile()
            && !self.config.anchoring.is_text()
            && self.shadow.grid().tile_count() > 1;
        let tiled = tiles_suit
            && small
            && (self.layout == Layout::Tiled
                || self.small_damage >= TILE_AFTER
                || self.layout == Layout::Nothing);
        if tiled {
            self.write_tiles(out)
        } else {
            self.write_single(1.0, out, now)
        }
    }

    /// Writes the tiles that changed, or all of them when the terminal does not have them.
    fn write_tiles(&mut self, out: &mut Vec<u8>) -> Result<Written, PresentError> {
        let all = self.shown != Shown::Full || self.layout != Layout::Tiled;
        if self.config.synchronized {
            sequence::begin_synchronized_update(out);
        }
        let mut tally = Tally::default();
        for index in 0..self.tile_ids.len() {
            if !all && !self.shadow.dirty_tiles().contains(index) {
                continue;
            }
            let rect = self.shadow.grid().tile(index);
            let staged = self.stager.stage(area_len(rect.size(), 4), |bytes| {
                self.shadow.copy_rect(rect, bytes);
            })?;
            tally.add(rect.area(), staged.data_len());
            let pixels = staged.pixels(rect.size());
            let (cells, placing) = (self.geometry.cells_over(rect), self.config.placing());
            transmit(self.tile_ids[index], pixels, cells, placing, out);
        }
        if let Layout::Single { which, .. } = self.layout {
            delete(self.single_ids[which], self.config.framing, out);
        }
        if self.config.synchronized {
            sequence::end_synchronized_update(out);
        }
        self.layout = Layout::Tiled;
        self.shown = Shown::Full;
        Ok(Written {
            strategy: Strategy::Tiled,
            tally,
            scale: 1.0,
        })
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
            let cost = self.cost(&frame);
            self.stager.release(frame.objects);
            if frame.seq == seq && self.config.acknowledged {
                let rtt = now.saturating_duration_since(frame.sent_at);
                // Measure this frame's service time from when the terminal could start processing
                // it until its fence arrived. On a link, the opening-query reply marks that start
                // regardless of round-trip latency, unless the frame waited behind the previous
                // one, in which case it started as soon as the previous frame finished.
                let reached = frame.reached_at.unwrap_or(frame.sent_at);
                let last = self.last_answer.unwrap_or(reached);
                let before = last.saturating_duration_since(frame.sent_at);
                let busy = self.estimates.waited(before);
                let started = if busy { last } else { last.max(reached) };
                let service = now.saturating_duration_since(started);
                self.estimates.record(cost, service, busy);
                if !busy {
                    self.estimates.prove(cost, rtt);
                }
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
    /// known any more, so the next frame redraws everything. Returns the sequence number of the
    /// rejected frame (the oldest frame in flight, because the terminal answers in order).
    pub(crate) fn on_error(&mut self, reply: &GraphicsReply) -> Option<u64> {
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
        self.in_flight.front().map(|frame| frame.seq)
    }

    /// Takes what the terminal shows of the surface to be unknown: the next presentation sends
    /// everything again. The surface's images may or may not still exist; sending them again
    /// replaces those that do.
    pub(crate) fn forget_images(&mut self) {
        self.shown = Shown::Unknown;
    }

    /// Takes the terminal to have none of the surface's images, as after entering the alternate
    /// screen or deleting them: the next presentation creates them afresh.
    pub(crate) fn images_gone(&mut self) {
        self.shown = Shown::Unknown;
        self.layout = Layout::Nothing;
        self.lingering = None;
        if let Some(link) = &mut self.link {
            link.forget_overlays();
        }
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
        if let Some(link) = &mut self.link {
            link.start(&mut self.shadow);
        }
        let tiles = self.shadow.grid().tile_count();
        self.tile_ids.truncate(tiles);
        while self.tile_ids.len() < tiles {
            self.tile_ids.push(ids.allocate());
        }
        self.pending = None;
        self.has_content = false;
        self.small_damage = 0;
        self.downscaler = None;
        self.scaler.reset();
    }

    /// Ensures the surface is left as a single exact full-resolution image (needed for surfaces
    /// that persist in scrollback), writing only what is missing into `out`.
    ///
    /// # Errors
    ///
    /// When staging pixel data fails.
    pub(crate) fn consolidate(
        &mut self,
        out: &mut Vec<u8>,
        now: Instant,
    ) -> Result<Option<Sent>, PresentError> {
        let changed = self.take_pending() && self.shadow.is_dirty();
        let single = self.shown == Shown::Full && self.layout != Layout::Tiled;
        let exact = single && self.link.as_ref().is_none_or(Link::is_one_exact_image);
        if !self.has_content || exact && !changed {
            return Ok(None);
        }
        self.scaler.reset();
        let sent = self.send(out, now, |presenter, link, out| match link {
            Some(link) => Ok(presenter.write_last(link, changed, out, now)),
            None => presenter.write_single(1.0, out, now),
        })?;
        Ok(Some(sent))
    }

    /// Writes the commands that delete the surface's images into `out`, and forgets them.
    pub(crate) fn delete_images(&mut self, out: &mut Vec<u8>) {
        if let Some(link) = &mut self.link {
            link.delete_overlays(&self.tile_ids, self.config.framing, out);
        }
        self.delete_shown(None, out);
        if let Some(which) = self.lingering.take() {
            delete(self.single_ids[which], self.config.framing, out);
        }
        self.layout = Layout::Nothing;
        self.shown = Shown::Unknown;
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

/// Converts `count` to `f64` for heuristic or statistical calculations where precision loss above
/// `2^53` does not matter.
#[expect(
    clippy::cast_precision_loss,
    reason = "only counts beyond 2^53 are rounded, and by very little"
)]
fn to_f64(count: u64) -> f64 {
    count as f64
}

/// Builds a placement covering `cells` (moving the cursor to their origin for cell placements, or
/// creating a virtual placement for placeholder text).
fn place(cells: CellRect, placing: Placing, out: &mut Vec<u8>) -> Placement {
    let (at, size) = (cells.pos(), cells.size());
    let placement = Placement::new()
        .id(PlacementId::ONE)
        .cells(u32::from(size.cols), u32::from(size.rows));
    if placing.virtual_placement {
        placement.virtual_placement()
    } else {
        sequence::cursor_to(out, at.col, at.row);
        placement.keep_cursor().z_index(placing.z_index)
    }
}

/// Builds an upload of `pixels` to image `id`, adding the transient hint when supported.
fn upload(id: ImageId, pixels: Pixels<'_>, placing: Placing) -> Transmit<'_> {
    let upload = Transmit::new(id, pixels)
        .quiet(placing.quiet)
        .framing(placing.framing);
    if placing.transient {
        upload.transient()
    } else {
        upload
    }
}

/// Transmits image `id` and [places](place) it over `cells`.
fn transmit(id: ImageId, pixels: Pixels<'_>, cells: CellRect, placing: Placing, out: &mut Vec<u8>) {
    let placement = place(cells, placing, out);
    upload(id, pixels, placing).display(placement).encode(out);
}

/// Deletes image `id` and frees its data.
fn delete(id: ImageId, framing: Framing, out: &mut Vec<u8>) {
    Delete::image(id)
        .free()
        .quiet(Quiet::Silent)
        .framing(framing)
        .encode(out);
}
