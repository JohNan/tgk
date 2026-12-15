//! Chooses the [`Detail`] level for frames sent over a link.
//!
//! Frames are encoded first and judged by how long their actual payload will take to send. Full
//! resolution is the default: an isolated slow update (like opening a new page) is worth the wait.
//! Detail drops only during sustained slow motion, and recovers as soon as the link can keep up.
//! Color precision drops first because it is hard to notice, followed by resolution.
//!
//! Resolution is only divided by whole numbers. Fractional scales blend sharp edges into new
//! colors, which makes text pages and charts *larger* than full resolution (0.85x and 0.7x took up
//! to 1.5x the bytes, whereas 0.5x takes less than half).

use std::time::{Duration, Instant};

use super::flow::Estimates;
use super::scale::{Preference, ScaleConfig};
use super::to_f64;

/// Target frame rate for motion before lowering resolution. On a bandwidth-limited link, 20 sharp
/// fps looks better than 60 blurry fps.
const FLUID_FPS: f64 = 20.0;

/// Supported integer resolution divisors, from sharpest to coarsest.
const DIVISORS: [u32; 4] = [1, 2, 3, 4];

/// Largest integer by which a frame's width and height are ever divided.
pub(super) const MOST_DIVISOR: u32 = DIVISORS[DIVISORS.len() - 1];

/// Tolerance below `min_scale` when matching a divisor, so `1/3` qualifies for `min_scale = 0.35`.
const SCALE_TOLERANCE: f64 = 0.02;

/// Fraction of the frame budget that a higher resolution must fit within before stepping up.
const COMFORTABLE: f64 = 0.85;

/// Fraction of the frame interval below which near-color frames leave enough headroom to switch to
/// exact colors (which are roughly 3x larger).
const ROOM_FOR_EXACT: f64 = 0.2;

/// Maximum fraction of the frame interval an exact-color frame may use before dropping to near
/// colors.
const MOST_EXACT: f64 = 0.75;

/// Maximum pause (in seconds) allowed when sending a full-resolution base frame during motion.
/// Paying this one-time hiccup lets subsequent partial updates stay sharp and fast instead of
/// staying stuck at a few blurry frames per second.
const LONGEST_HICCUP: f64 = 2.0;

/// How many times its time budget a downscaled frame may take before lowering resolution further.
const MOST_BUDGETS: f64 = 2.0;

/// Maximum size ratio (relative to `full / divisor`) allowed for coarse patches to be considered
/// worthwhile. Photos and video stay well below this, whereas text and charts barely shrink and
/// lose more clarity than they save in bytes.
const MOST_LEFT: f64 = 1.2;

/// Like [`MOST_LEFT`], but for newly exposed strips while scrolling or panning, measured against
/// the full-resolution size itself rather than `full / divisor`.
///
/// Small savings are worthwhile here because a frame that arrives sooner leaves less new content
/// for the next one.
const MOST_LEFT_MOVING: f64 = 0.85;

/// Maximum fraction of the surface allowed to scroll out of view while a full-resolution frame is
/// in transit.
const MOST_MOVED: f64 = 0.6;

/// Initial and maximum backoff durations to stay at full resolution after coarse encoding fails to
/// save enough bytes (doubles on consecutive failures).
const SHARP_FOR: Duration = Duration::from_secs(1);
const LONGEST_SHARP: Duration = Duration::from_secs(8);

/// How long a higher resolution must fit comfortably before stepping resolution back up.
const RISE_AFTER: Duration = Duration::from_millis(250);

/// Interval between full-resolution probes while sending coarse frames.
const TRY_EVERY: Duration = Duration::from_millis(500);

/// Optimistic lower-bound factor on the estimated full-surface size. If even this fraction would
/// take too long, skip probing full resolution.
const LEAST_WHOLE: f64 = 0.6;

/// Maximum gap between slow frames for them to count as sustained motion.
const SUSTAINED: Duration = Duration::from_millis(500);

/// Maximum time (in seconds) a single isolated update may occupy the link at full resolution.
const PATIENCE: f64 = 0.4;

/// Target byte cap for the first frame on an unmeasured link (~0.5 s at 1 Mbit/s, yet large enough
/// to measure faster links).
const FIRST_BYTES: f64 = 65_536.0;

/// Empirical exponent for how bytes per pixel grow as resolution shrinks (`divisor^DENSITY`,
/// because downscaling packs detail closer together). Measured around 0.4 for photos and 0.7 to
/// 1.0 for text pages and charts.
const DENSITY: f64 = 0.75;

/// Encoding fidelity for a frame, from highest to lowest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Detail {
    /// Full resolution with exact pixel colors.
    Exact,
    /// Full resolution with nearly exact colors.
    Near,
    /// Downscaled so each `n x n` block of pixels is averaged into one pixel.
    Coarse(u32),
}

impl Detail {
    /// Scale factor applied to surface dimensions (`1.0` for full resolution, `1 / n` for coarse).
    pub(super) fn scale(self) -> f64 {
        match self {
            Self::Exact | Self::Near => 1.0,
            Self::Coarse(side) => 1.0 / f64::from(side),
        }
    }
}

/// Summary of what changed in a frame, used to decide encoding detail.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Change {
    /// Number of pixels to encode.
    pub(super) pixels: u64,
    /// Number of pixels that would be downscaled: equal to `pixels` for partial updates, `surface`
    /// if downscaling requires resending the whole image, or `0` if downscaling is not supported.
    pub(super) divides: u64,
    /// Total pixels in the surface.
    pub(super) surface: u64,
    /// True when only a small portion of the surface changed.
    pub(super) little: bool,
    /// True when content scrolled or panned and `pixels` are the newly exposed edges.
    pub(super) moving: bool,
}

impl Change {
    /// Returns whether downscaling this change leaves the rest of the surface untouched.
    fn is_partial(self) -> bool {
        self.divides < self.surface
    }
}

/// In-progress detail negotiation for a single frame.
#[derive(Debug, Clone, Copy)]
pub(super) struct Frame {
    now: Instant,
    change: Change,
    /// Detail level to encode next.
    pub(super) detail: Detail,
    /// True if a recent frame also exceeded the budget (sustained motion).
    sustained: bool,
    /// True if this frame is probing full resolution while motion is coarse.
    tries: bool,
    /// Encoded byte size at full resolution (`Detail::Near`), once measured.
    full: Option<f64>,
}

impl Frame {
    /// Creates a full-surface coarse frame at `now` downscaled by `divisor`.
    pub(super) fn divided(now: Instant, surface: u64, divisor: u32) -> Self {
        Self {
            now,
            change: Change {
                pixels: surface,
                divides: surface,
                surface,
                little: false,
                moving: false,
            },
            detail: Detail::Coarse(divisor),
            sustained: true,
            tries: false,
            full: None,
        }
    }
}

/// Decision after encoding a frame at a candidate [`Detail`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Verdict {
    /// Send the frame as encoded.
    Send,
    /// Re-encode using the updated [`Frame::detail`].
    Again,
    /// Send the earlier full-resolution encoding because downscaling did not save enough.
    Keep,
}

/// Timing model combining link transfer and CPU encoding speed.
#[derive(Debug, Clone, Copy)]
pub(super) struct Pace<'a> {
    pub(super) estimates: &'a Estimates,
    /// Encoding cost in seconds per pixel.
    pub(super) encoding: f64,
}

impl Pace<'_> {
    /// Predicted time between frames for a `bytes`-sized payload of `pixels` pixels. Because the
    /// next frame encodes while the current one crosses the link, the slower stage dominates.
    /// Returns `None` while link throughput is still unknown.
    fn of(self, bytes: f64, pixels: f64) -> Option<f64> {
        let crossing = self.estimates.predict(bytes)?;
        Some(crossing.max(self.encoding * pixels))
    }

    /// Returns whether transferring `bytes` exceeds [`PATIENCE`].
    pub(super) fn is_long(self, bytes: usize) -> bool {
        let takes = self.estimates.predict(to_f64(bytes as u64));
        takes.is_some_and(|takes| takes > PATIENCE)
    }

    /// Predicted frame time after dividing resolution by `divisor`, given `full` bytes for
    /// `pixels` pixels at full resolution.
    fn of_divided(self, full: f64, pixels: u64, divisor: u32) -> Option<f64> {
        let squares = to_f64(pixels) / f64::from(divisor * divisor);
        self.of(divided(full, divisor), squares)
    }
}

/// Expected size of subsequent updates once a full-resolution base frame is on screen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum After {
    /// The whole surface (or nearly all of it) keeps changing.
    All,
    /// Only this fraction of the surface keeps changing.
    Part(f64),
    /// Content is scrolling or panning: `share` of the surface became newly visible over `time`.
    Moving { share: f64, time: Duration },
}

/// Tracks link pressure and chooses the [`Detail`] level for each frame.
#[derive(Debug, Clone)]
pub(super) struct Quality {
    /// Whether resolution downscaling is enabled.
    enabled: bool,
    /// Highest index into [`DIVISORS`] permitted by `min_scale`.
    last: usize,
    /// Minimum frame interval at max FPS, and target frame budget during motion (in seconds).
    interval: f64,
    budget: f64,
    /// Current index into [`DIVISORS`] for frames in motion.
    rung: usize,
    /// Whether the link currently has headroom for exact colors.
    exact: bool,
    /// Timestamp of the last full-resolution frame that exceeded `budget`.
    heavy_at: Option<Instant>,
    /// When a higher resolution first started fitting comfortably.
    fits_since: Option<Instant>,
    /// Timestamp of the last full-resolution probe while downscaled.
    tried_at: Option<Instant>,
    /// Estimated full-resolution byte size of the whole surface, extrapolated from the last coarse
    /// full-surface frame.
    whole: f64,
    /// When coarse encoding last failed to save enough bytes, and how long to stay at full
    /// resolution afterward.
    futile_at: Option<Instant>,
    sharp_for: Duration,
    #[cfg(test)]
    changes: u64,
}

impl Quality {
    /// Creates a quality controller for a maximum frame cadence of `interval`.
    pub(super) fn new(config: ScaleConfig, interval: Duration) -> Self {
        let least = config.min_scale - SCALE_TOLERANCE;
        let allowed = |&divisor: &u32| 1.0 / f64::from(divisor) >= least;
        let interval = interval.as_secs_f64();
        let fluid = interval.max(1.0 / FLUID_FPS);
        Self {
            enabled: config.enabled,
            last: DIVISORS.iter().rposition(allowed).unwrap_or(0),
            interval,
            budget: match config.prefer {
                Preference::Smoothness => fluid,
                Preference::Sharpness => 2.0 * fluid,
            },
            rung: 0,
            exact: false,
            heavy_at: None,
            fits_since: None,
            tried_at: None,
            whole: 0.0,
            futile_at: None,
            sharp_for: Duration::ZERO,
            #[cfg(test)]
            changes: 0,
        }
    }

    /// Current resolution divisor for frames in motion.
    pub(super) fn divisor(&self) -> u32 {
        DIVISORS[self.rung]
    }

    #[cfg(test)]
    pub(super) fn changes(&self) -> u64 {
        self.changes
    }

    /// Starts detail selection for a frame with the given `change`.
    pub(super) fn begin(&mut self, now: Instant, change: Change) -> Frame {
        let reduced = self.rung > 0 && change.divides > 0;
        // Probe full resolution periodically, and immediately for small changes.
        let tries = reduced && (self.is_try_due(now) || change.little);
        if tries {
            self.tried_at = Some(now);
        }
        Frame {
            now,
            change,
            detail: if reduced && !tries {
                Detail::Coarse(self.divisor())
            } else if self.exact && !reduced {
                Detail::Exact
            } else {
                Detail::Near
            },
            sustained: self
                .heavy_at
                .is_some_and(|last| now.saturating_duration_since(last) <= SUSTAINED),
            tries,
            full: None,
        }
    }

    /// Evaluates an encoded `frame` of `bytes` and decides whether to send, retry, or keep full
    /// resolution.
    pub(super) fn judge(&mut self, frame: &mut Frame, bytes: usize, pace: Pace<'_>) -> Verdict {
        let bytes = to_f64(bytes as u64);
        let scale = frame.detail.scale();
        let pixels = to_f64(frame.change.pixels) * scale * scale;
        let verdict = match (frame.detail, pace.of(bytes, pixels)) {
            (Detail::Coarse(_), None) => None,
            (_, None) => self.judge_first(frame, bytes),
            (Detail::Exact, Some(takes)) => {
                self.exact = takes <= MOST_EXACT * self.interval;
                (takes > self.budget).then_some(Detail::Near)
            }
            (Detail::Near, Some(takes)) => self.judge_near(frame, bytes, takes, pace),
            (Detail::Coarse(divisor), Some(_)) => {
                if self.is_futile(frame, bytes, divisor) {
                    return Verdict::Keep;
                }
                self.judge_coarse(frame, bytes, divisor, pace)
            }
        };
        match verdict {
            Some(detail) => {
                frame.detail = detail;
                Verdict::Again
            }
            None => Verdict::Send,
        }
    }

    /// Shifts timestamps recorded at `started` forward to `at` once encoding finishes, so a
    /// frame's encoding time does not count toward intervals measured from it.
    pub(super) fn on_encoded(&mut self, started: Instant, at: Instant) {
        let noted = [&mut self.heavy_at, &mut self.tried_at, &mut self.futile_at];
        for noted in noted.into_iter().flatten() {
            if *noted == started {
                *noted = at;
            }
        }
    }

    /// Returns whether `frame` is allowed to be downscaled.
    fn can_divide(&self, frame: &Frame) -> bool {
        self.enabled && frame.change.divides > 0
    }

    /// Evaluates the first full-resolution frame before link speed is known, downscaling if it
    /// exceeds `FIRST_BYTES` so we can measure the link without stalling.
    fn judge_first(&self, frame: &Frame, bytes: f64) -> Option<Detail> {
        if !self.can_divide(frame) || bytes <= FIRST_BYTES {
            return None;
        }
        let rung = self.least(|divisor| divided(bytes, divisor) <= FIRST_BYTES);
        (rung > 0).then_some(Detail::Coarse(DIVISORS[rung]))
    }

    /// Evaluates a `Detail::Near` frame expected to take `takes` seconds, returning a coarser
    /// detail to try if needed.
    fn judge_near(
        &mut self,
        frame: &mut Frame,
        bytes: f64,
        takes: f64,
        pace: Pace<'_>,
    ) -> Option<Detail> {
        self.exact = takes <= ROOM_FOR_EXACT * self.interval;
        frame.full = Some(bytes);
        if frame.tries {
            if takes <= COMFORTABLE * self.budget {
                self.reset();
                return None;
            }
            return Some(Detail::Coarse(self.divisor()));
        }
        let stays_sharp = self
            .futile_at
            .is_some_and(|at| frame.now < at + self.sharp_for);
        if takes <= self.budget || stays_sharp {
            return None;
        }
        self.heavy_at = Some(frame.now);
        // Avoid blurring the whole surface for a single isolated frame or a tiny update.
        let excused = !frame.sustained || frame.change.little && !frame.change.is_partial();
        if !self.can_divide(frame) || excused && takes <= PATIENCE {
            return None;
        }
        // Extrapolate payload size to the region downscaling covers, and drop at least one rung
        // since full resolution already exceeded budget.
        let of_all = to_f64(frame.change.divides) / to_f64(frame.change.pixels.max(1));
        let rung = self.fitting(bytes * of_all, frame.change.divides, pace);
        self.set(rung.max(1).min(self.last));
        (self.rung > 0).then(|| Detail::Coarse(self.divisor()))
    }

    /// Returns whether downscaling by `divisor` saved too few bytes compared to full resolution.
    /// When true, resets to full resolution and backs off downscaling for a while.
    fn is_futile(&mut self, frame: &Frame, bytes: f64, divisor: u32) -> bool {
        let Some(full) = frame.full.filter(|_| frame.change.is_partial()) else {
            return false;
        };
        let most = if frame.change.moving {
            MOST_LEFT_MOVING
        } else {
            MOST_LEFT / f64::from(divisor)
        };
        if bytes <= full * most {
            self.sharp_for = Duration::ZERO;
            return false;
        }
        self.reset();
        self.futile_at = Some(frame.now);
        self.sharp_for = (self.sharp_for * 2).clamp(SHARP_FOR, LONGEST_SHARP);
        true
    }

    /// Evaluates a coarse frame of `bytes` downscaled by `divisor`, stepping down immediately if it
    /// is still too slow or stepping up after sustained headroom.
    fn judge_coarse(
        &mut self,
        frame: &Frame,
        bytes: f64,
        divisor: u32,
        pace: Pace<'_>,
    ) -> Option<Detail> {
        let Frame { now, change, .. } = *frame;
        let full = bytes / divided(1.0, divisor);
        if !change.is_partial() {
            self.whole = full;
        }
        let rung = self.fitting(full, change.pixels, pace);
        if DIVISORS[rung] > divisor {
            self.fits_since = None;
            self.set(rung);
            return Some(Detail::Coarse(self.divisor()));
        }
        // Only step up to coarse rungs here; full resolution is probed separately because partial
        // updates can make it cheaper than this estimate.
        let higher = self.rung.saturating_sub(1).max(1);
        let takes = pace.of_divided(full, change.pixels, DIVISORS[higher]);
        let fits = takes.is_some_and(|takes| takes <= COMFORTABLE * self.budget);
        if higher >= self.rung || !fits {
            self.fits_since = None;
        } else if now.saturating_duration_since(*self.fits_since.get_or_insert(now)) >= RISE_AFTER {
            self.fits_since = None;
            self.set(higher);
        }
        None
    }

    /// Returns whether to probe sending a full-resolution base image while motion is downscaled:
    /// periodically on a timer, or immediately when only a `little` of the surface changed.
    pub(super) fn is_whole_due(&mut self, now: Instant, little: bool) -> bool {
        let due = self.rung > 0 && (little || self.is_try_due(now));
        if due {
            self.tried_at = Some(now);
        }
        due
    }

    /// Cheap pre-check for whether [`returns_whole`](Self::returns_whole) could plausibly succeed,
    /// avoiding a wasted full-resolution encode.
    ///
    /// Only link transfer time is checked here because full-resolution encoding speed is not
    /// re-measured while frames are downscaled.
    pub(super) fn may_return_whole(
        &self,
        after: After,
        little: bool,
        estimates: &Estimates,
    ) -> bool {
        let most = if after == After::All && !little {
            COMFORTABLE * self.budget
        } else {
            LONGEST_HICCUP
        };
        let takes = estimates.predict(LEAST_WHOLE * self.whole);
        takes.is_some_and(|takes| takes <= most)
    }

    /// Decides whether to send a full-resolution image of the entire surface (`bytes`) during
    /// ongoing motion.
    ///
    /// Sending the full image causes a one-time hiccup, which pays off if subsequent updates
    /// (`after`) will fit at full resolution, or as coarse partial updates over a sharp background.
    /// Small changes (`little`) always justify returning to full resolution within `PATIENCE`.
    pub(super) fn returns_whole(
        &mut self,
        bytes: usize,
        after: After,
        little: bool,
        surface: u64,
        pace: Pace<'_>,
    ) -> bool {
        let (bytes, surface) = (to_f64(bytes as u64), to_f64(surface));
        let seconds = |share: f64| pace.of(bytes * share, surface * share);
        let Some(whole) = seconds(1.0) else {
            return false;
        };
        // Budget for subsequent frames at full resolution and at the current coarse divisor.
        let (share, most, most_divided) = match after {
            After::All => (1.0, self.budget, 0.0),
            After::Part(share) => (share, self.budget, MOST_BUDGETS * self.budget),
            // Newly exposed content grows proportionally with elapsed time. If we can send it
            // faster than it accumulated, subsequent frames will catch up, provided most of the
            // full image has not scrolled out of view before it arrives.
            After::Moving { share, time } => {
                let time = time.as_secs_f64().max(f64::EPSILON);
                if share * whole / time > MOST_MOVED {
                    return false;
                }
                let most = self.budget.max(time);
                (share, most, COMFORTABLE * most)
            }
        };
        let fits = seconds(share).is_some_and(|takes| takes <= COMFORTABLE * most);
        if little && whole <= PATIENCE || whole <= LONGEST_HICCUP && fits {
            self.reset();
            return true;
        }
        let next = divided(share, self.divisor());
        let fits = seconds(next).is_some_and(|takes| takes <= most_divided);
        whole <= LONGEST_HICCUP && fits
    }

    /// Resets back to full resolution (for example, once motion stops).
    pub(super) fn reset(&mut self) {
        self.set(0);
        self.heavy_at = None;
        self.fits_since = None;
        self.tried_at = None;
    }

    fn is_try_due(&self, now: Instant) -> bool {
        self.tried_at
            .is_none_or(|last| now.saturating_duration_since(last) >= TRY_EVERY)
    }

    /// Returns the smallest divisor whose predicted frame time fits. Going coarser than 1/2 is only
    /// allowed when frame rate would otherwise drop below half of target: 1/2 on a high-DPI display
    /// matches a standard display, whereas 1/3 becomes hard to read.
    fn fitting(&self, full: f64, pixels: u64, pace: Pace<'_>) -> usize {
        self.least(|divisor| {
            let most = if divisor == 1 {
                self.budget
            } else {
                MOST_BUDGETS * self.budget
            };
            pace.of_divided(full, pixels, divisor)
                .is_none_or(|takes| takes <= most)
        })
    }

    /// Returns the first allowed rung whose divisor satisfies `fits`, or `self.last`.
    fn least(&self, fits: impl Fn(u32) -> bool) -> usize {
        (0..=self.last)
            .find(|&rung| fits(DIVISORS[rung]))
            .unwrap_or(self.last)
    }

    fn set(&mut self, rung: usize) {
        #[cfg(test)]
        {
            self.changes += u64::from(rung != self.rung);
        }
        self.rung = rung;
    }
}

/// Predicts the byte size after dividing resolution by `divisor`, given `full` bytes at full
/// resolution.
fn divided(full: f64, divisor: u32) -> f64 {
    full * f64::from(divisor).powf(DENSITY - 2.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Duration = Duration::from_micros(16_667);

    /// Surface area in pixels.
    const SURFACE: u64 = 3_500_000;

    fn enabled() -> Quality {
        with_config(ScaleConfig {
            enabled: true,
            ..ScaleConfig::default()
        })
    }

    fn with_config(config: ScaleConfig) -> Quality {
        Quality::new(config, FRAME)
    }

    /// Builds link estimates for `megabytes` MB/s.
    fn link(megabytes: f64) -> Estimates {
        Estimates::measured(megabytes * 1e6)
    }

    fn pace(estimates: &Estimates) -> Pace<'_> {
        Pace {
            estimates,
            encoding: 0.0,
        }
    }

    /// Full-surface change.
    const ALL: Change = Change {
        pixels: SURFACE,
        divides: SURFACE,
        surface: SURFACE,
        little: false,
        moving: false,
    };

    /// Quarter-surface partial change.
    const PART: Change = Change {
        pixels: SURFACE / 4,
        divides: SURFACE / 4,
        ..ALL
    };

    /// Simulates encoding and judging one frame at `now`, returning the sent [`Detail`] and how
    /// many times it was encoded.
    ///
    /// `exact` and `near` are its full-resolution byte sizes in exact and nearly exact colors;
    /// `coarse` gives the fraction of `near` remaining for a given resolution divisor.
    fn run(
        quality: &mut Quality,
        now: Instant,
        change: Change,
        (exact, near, coarse): (usize, usize, fn(u32) -> f64),
        link: &Estimates,
    ) -> (Detail, u32) {
        #[expect(clippy::cast_precision_loss, reason = "test sizes")]
        let near_bytes = near as f64;
        let mut frame = quality.begin(now, change);
        let mut encoded = 0;
        loop {
            encoded += 1;
            assert!(encoded < 6, "no end to it");
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "test sizes"
            )]
            let bytes = match frame.detail {
                Detail::Exact => exact,
                Detail::Near => near,
                Detail::Coarse(divisor) => (near_bytes * coarse(divisor)) as usize,
            };
            match quality.judge(&mut frame, bytes, pace(link)) {
                Verdict::Send => return (frame.detail, encoded),
                Verdict::Keep => return (Detail::Near, encoded),
                Verdict::Again => {}
            }
        }
    }

    /// Video-like content whose coarse size shrinks as predicted.
    fn video(divisor: u32) -> f64 {
        divided(1.0, divisor)
    }

    /// Chart-like content whose coarse size barely shrinks.
    fn chart(_: u32) -> f64 {
        0.8
    }

    #[test]
    fn frames_that_fit_stay_at_full_resolution() {
        let mut quality = enabled();
        let start = Instant::now();
        for frame in 0..100 {
            // 400 KB at 10 MB/s: 40 ms, or 25 frames a second.
            let now = start + FRAME * 3 * frame;
            let sizes = (1_200_000, 400_000, video as fn(u32) -> f64);
            let sent = run(&mut quality, now, ALL, sizes, &link(10.0));
            assert_eq!(sent, (Detail::Near, 1));
        }
        assert_eq!(quality.changes(), 0);
    }

    #[test]
    fn time_spent_encoding_is_no_pause() {
        let mut quality = enabled();
        let (sizes, link) = ((2_400_000, 800_000, video as fn(u32) -> f64), link(4.0));
        let slow = Duration::from_millis(700);
        let first = Instant::now();
        let sent = run(&mut quality, first, ALL, sizes, &link);
        assert_eq!(
            sent,
            (Detail::Near, 1),
            "first heavy frame may be a one-off"
        );
        quality.on_encoded(first, first + slow);
        let second = first + slow + FRAME;
        let sent = run(&mut quality, second, ALL, sizes, &link);
        assert_eq!(
            sent,
            (Detail::Coarse(2), 2),
            "slow encoding did not break motion"
        );
        assert!(quality.is_whole_due(second, false));
        quality.on_encoded(second, second + slow);
        assert!(!quality.is_whole_due(second + slow + FRAME, false));
        assert!(quality.is_whole_due(second + slow + TRY_EVERY, false));
        // Downscaling this chart does not save enough bytes, so frames stay sharp for `SHARP_FOR`
        // after encoding finishes, not from when encoding began.
        let mut quality = enabled();
        let chart = (2_400_000, 800_000, chart as fn(u32) -> f64);
        run(&mut quality, first, PART, chart, &link);
        let sent = run(&mut quality, first + FRAME, PART, chart, &link);
        assert_eq!(sent, (Detail::Near, 2));
        quality.on_encoded(first + FRAME, first + SHARP_FOR);
        for later in [SHARP_FOR * 3 / 2, SHARP_FOR * 3 / 2 + FRAME] {
            let sent = run(&mut quality, first + later, PART, chart, &link);
            assert_eq!(sent, (Detail::Near, 1));
        }
    }

    #[test]
    fn a_single_heavy_change_is_worth_the_wait() {
        let mut quality = enabled();
        let now = Instant::now();
        // A page opened over 4 MB/s takes 200 ms. Another follows a second later.
        for page in 0..3 {
            let at = now + Duration::from_secs(page);
            let sent = run(
                &mut quality,
                at,
                ALL,
                (2_400_000, 800_000, video),
                &link(4.0),
            );
            assert_eq!(sent, (Detail::Near, 1), "page {page}");
        }
        // A single frame that would stall the link for 2 s is downscaled immediately.
        let mut quality = enabled();
        let sizes = (9_000_000, 8_000_000, video as fn(u32) -> f64);
        let (detail, _) = run(&mut quality, now, ALL, sizes, &link(4.0));
        assert_eq!(detail, Detail::Coarse(3));
    }

    #[test]
    fn small_changes_do_not_blur_what_follows() {
        let mut quality = enabled();
        let start = Instant::now();
        let letter = Change {
            pixels: 400,
            divides: 400,
            little: true,
            ..ALL
        };
        // A letter leaves the link nearly idle, so exact colors are tried next.
        let sent = run(&mut quality, start, letter, (900, 300, chart), &link(4.0));
        assert_eq!(sent, (Detail::Near, 1));
        // Opening a page takes 600 ms in exact colors and 200 ms in near colors. Even though it is
        // encoded twice, it is still the first slow frame and stays at full resolution.
        let page = (2_400_000, 800_000, video as fn(u32) -> f64);
        let sent = run(&mut quality, start + FRAME, ALL, page, &link(4.0));
        assert_eq!(sent, (Detail::Near, 2));
        assert_eq!(quality.divisor(), 1);
    }

    /// Sends two consecutive frames of `bytes` each and returns the detail chosen for the second.
    fn run_motion(quality: &mut Quality, at: Instant, bytes: usize, link: &Estimates) -> Detail {
        run(quality, at, ALL, (bytes * 3, bytes, video), link);
        run(
            quality,
            at + FRAME * 4,
            ALL,
            (bytes * 3, bytes, video),
            link,
        )
        .0
    }

    #[test]
    fn heavy_motion_gives_way_to_half_the_resolution() {
        let mut quality = enabled();
        let now = Instant::now();
        // 600 KB at 10 MB/s takes 60 ms.
        let sizes = (1_800_000, 600_000, video as fn(u32) -> f64);
        let (single, _) = run(&mut quality, now, ALL, sizes, &link(10.0));
        assert_eq!(single, Detail::Near, "a single change");
        let detail = run_motion(&mut quality, now + FRAME, 600_000, &link(10.0));
        assert_eq!(detail, Detail::Coarse(2));
        assert_eq!(quality.divisor(), 2);
    }

    #[test]
    fn frame_rate_gives_way_before_pictures_become_illegible() {
        let now = Instant::now();
        // At 1/2 resolution a frame takes ~63 ms (~16 fps), which beats 1/3 at ~26 fps.
        let detail = run_motion(&mut enabled(), now, 1_500_000, &link(10.0));
        assert_eq!(detail, Detail::Coarse(2));
        // When even 1/2 is far too slow, resolution drops further down to `min_scale`.
        let detail = run_motion(&mut enabled(), now, 1_500_000, &link(1.0));
        assert_eq!(detail, Detail::Coarse(3));
        for (min_scale, expected) in [
            (1.0, Detail::Near),
            (0.5, Detail::Coarse(2)),
            (0.35, Detail::Coarse(3)),
            (0.25, Detail::Coarse(4)),
            (0.01, Detail::Coarse(4)),
        ] {
            let mut quality = with_config(ScaleConfig {
                enabled: true,
                min_scale,
                ..ScaleConfig::default()
            });
            let detail = run_motion(&mut quality, now, 9_000_000, &link(1.0));
            assert_eq!(detail, expected, "{min_scale}");
        }
    }

    #[test]
    fn a_slow_computer_counts_as_much_as_a_slow_link() {
        // Full frames cross in 4 ms, but take 130 ms to encode.
        let estimates = link(100.0);
        let pace = Pace {
            estimates: &estimates,
            encoding: 0.130 / to_f64(SURFACE),
        };
        let mut quality = enabled();
        let now = Instant::now();
        let mut details = Vec::new();
        for number in 0..3 {
            let mut frame = quality.begin(now + FRAME * 8 * number, ALL);
            while quality.judge(&mut frame, 400_000, pace) == Verdict::Again {}
            details.push(frame.detail);
        }
        assert_eq!(
            details,
            [Detail::Near, Detail::Coarse(2), Detail::Coarse(2)]
        );
    }

    #[test]
    fn resolution_rises_a_step_at_a_time_once_the_link_allows() {
        let mut quality = enabled();
        let start = Instant::now();
        run_motion(&mut quality, start, 1_500_000, &link(1.0));
        assert_eq!(quality.divisor(), 3);
        let fast = link(60.0);
        let mut seen = vec![quality.divisor()];
        let divided = |quality: &mut Quality, at: u32, estimates: &Estimates| {
            let now = start + FRAME * at;
            let mut frame = Frame::divided(now, SURFACE, quality.divisor());
            let verdict = quality.judge(&mut frame, 400_000, pace(estimates));
            (verdict, frame.detail)
        };
        for at in 5..=60 {
            let (verdict, _) = divided(&mut quality, at, &fast);
            assert_eq!(verdict, Verdict::Send);
            if quality.divisor() != seen[seen.len() - 1] {
                seen.push(quality.divisor());
            }
        }
        // Recovers up to 1/2 here; full resolution is probed separately.
        assert_eq!(seen, [3, 2]);
        // Drops back down immediately if the link slows again.
        let verdict = divided(&mut quality, 61, &link(1.0));
        assert_eq!(verdict, (Verdict::Again, Detail::Coarse(3)));
    }

    #[test]
    fn full_resolution_returns_when_what_changes_would_fit() {
        let start = Instant::now();
        let heavy = (2_700_000, 900_000, video as fn(u32) -> f64);
        let light = (600_000, 200_000, video as fn(u32) -> f64);
        let mut quality = enabled();
        run(&mut quality, start, PART, heavy, &link(10.0));
        let sent = run(&mut quality, start + FRAME * 5, PART, heavy, &link(10.0));
        assert_eq!(sent, (Detail::Coarse(2), 2));
        // Full resolution is probed immediately and then every 500 ms, not on every frame.
        let mut tries = Vec::new();
        for number in 6..66 {
            let (detail, encoded) = run(
                &mut quality,
                start + FRAME * number,
                PART,
                heavy,
                &link(10.0),
            );
            assert_eq!(detail, Detail::Coarse(2));
            if encoded > 1 {
                tries.push(number);
            }
        }
        assert_eq!(tries, [6, 36]);
        // Once updates fit, full resolution returns on the next probe, or immediately for small
        // changes.
        let now = start + FRAME * 65;
        let little = Change {
            little: true,
            ..PART
        };
        for (change, at, divisor) in [(PART, now, 2), (PART, now + FRAME, 1), (little, now, 1)] {
            let mut quality = quality.clone();
            run(&mut quality, at, change, light, &link(10.0));
            assert_eq!(quality.divisor(), divisor, "{change:?}");
        }
    }

    #[test]
    fn a_whole_picture_is_worth_a_hiccup_if_little_of_it_moves() {
        let start = Instant::now();
        let halved = || {
            let mut quality = enabled();
            run_motion(&mut quality, start, 900_000, &link(10.0));
            assert_eq!(quality.divisor(), 2);
            quality
        };
        let returns = |quality: &mut Quality, bytes, after, little| {
            quality.returns_whole(bytes, after, little, SURFACE, pace(&link(10.0)))
        };
        // Full surface keeps changing at 90 ms/frame: stay coarse.
        assert!(!returns(&mut halved(), 900_000, After::All, false));
        // Only a third keeps changing, which fits at full resolution.
        let mut quality = halved();
        assert!(returns(&mut quality, 900_000, After::Part(0.33), false));
        assert_eq!(quality.divisor(), 1);
        // Half of a 1.8 MB surface will not fit at full resolution, but fits at 1/2 while leaving
        // the rest sharp.
        let mut quality = halved();
        assert!(returns(&mut quality, 1_800_000, After::Part(0.5), false));
        assert_eq!(quality.divisor(), 2);
        // A 3 s hiccup exceeds LONGEST_HICCUP.
        assert!(!returns(
            &mut halved(),
            30_000_000,
            After::Part(0.01),
            false
        ));
        // Even on a whole-image-only terminal, a small change justifies returning to full
        // resolution.
        assert!(returns(&mut halved(), 900_000, After::All, true));
    }

    #[test]
    fn the_whole_is_not_tried_in_vain() {
        let start = Instant::now();
        let mut quality = enabled();
        // Full-surface video is 900 KB/frame at full resolution and under half that at 1/2.
        for number in 0..3 {
            let sizes = (2_700_000, 900_000, video as fn(u32) -> f64);
            run(
                &mut quality,
                start + FRAME * 4 * number,
                ALL,
                sizes,
                &link(10.0),
            );
        }
        assert_eq!(quality.divisor(), 2);
        let has_chance =
            |after, little, megabytes| quality.may_return_whole(after, little, &link(megabytes));
        assert!(!has_chance(After::All, false, 10.0));
        // Succeeds on a faster link, for small changes, or when only part of the surface changes.
        assert!(has_chance(After::All, false, 20.0));
        assert!(has_chance(After::All, true, 10.0));
        assert!(has_chance(After::Part(0.2), false, 10.0));
        // Still rejected if transferring the full image alone takes many seconds.
        assert!(!has_chance(After::Part(0.01), true, 0.2));

        // Probed every 500 ms, or immediately on small changes.
        let later = start + Duration::from_secs(2);
        assert!(quality.is_whole_due(later, false));
        assert!(!quality.is_whole_due(later + FRAME, false), "just tried");
        assert!(quality.is_whole_due(later + FRAME, true));
        assert!(!enabled().is_whole_due(later, true), "it is shown already");
    }

    #[test]
    fn pictures_that_cannot_be_divided_take_their_time() {
        let mut quality = enabled();
        let start = Instant::now();
        let fixed = Change { divides: 0, ..ALL };
        let sizes = (6_000_000, 2_000_000, video as fn(u32) -> f64);
        let unknown = run(&mut quality, start, fixed, sizes, &Estimates::of_link());
        assert_eq!(unknown, (Detail::Near, 1));
        // Stays at full resolution even after other frames have stepped down.
        run_motion(&mut quality, start, 1_500_000, &link(10.0));
        assert_eq!(quality.divisor(), 2);
        let sent = run(&mut quality, start + FRAME * 8, fixed, sizes, &link(1.0));
        assert_eq!(sent, (Detail::Near, 1));
    }

    #[test]
    fn scrolling_returns_to_full_resolution_if_it_can_catch_up() {
        let start = Instant::now();
        let returns = |share, millis| {
            let mut quality = enabled();
            run_motion(&mut quality, start, 900_000, &link(10.0));
            let time = Duration::from_millis(millis);
            let after = After::Moving { share, time };
            let returns =
                quality.returns_whole(6_000_000, after, false, SURFACE, pace(&link(10.0)));
            (returns, quality.divisor())
        };
        // Full image takes 600 ms. A third scrolled in over 400 ms and takes 200 ms to send, so
        // subsequent frames shrink and catch up.
        assert_eq!(returns(0.33, 400), (true, 1));
        // A third in 200 ms only fits at 1/2, and the full image would scroll completely out of
        // view before arriving.
        assert_eq!(returns(0.33, 200), (false, 2));
        // A tenth in 60 ms has the same scroll speed.
        assert_eq!(returns(0.1, 60), (false, 2));
        // At half that speed, the link can keep up.
        assert_eq!(returns(0.05, 60), (true, 1));
    }

    #[test]
    fn the_first_frame_measures_the_link() {
        let unknown = Estimates::of_link();
        let now = Instant::now();
        let mut quality = enabled();
        // Small enough to send at full resolution.
        let sent = run(&mut quality, now, ALL, (180_000, 60_000, video), &unknown);
        assert_eq!(sent, (Detail::Near, 1));
        // Larger first frames are downscaled without locking in a coarse divisor for later motion.
        let sent = run(&mut quality, now, ALL, (420_000, 140_000, video), &unknown);
        assert_eq!(sent, (Detail::Coarse(2), 2));
        assert_eq!(quality.divisor(), 1);
        let mut off = with_config(ScaleConfig::default());
        let sent = run(&mut off, now, ALL, (27_000_000, 9_000_000, video), &unknown);
        assert_eq!(sent, (Detail::Near, 1));
    }

    #[test]
    fn colors_are_exact_while_the_link_has_room() {
        let mut quality = enabled();
        let now = Instant::now();
        let mut send = |exact, near| {
            let sizes = (exact, near, video as fn(u32) -> f64);
            run(&mut quality, now, PART, sizes, &link(50.0)).0
        };
        // 30 KB at 50 MB/s leaves ample headroom, so the next frame upgrades to exact colors.
        assert_eq!(send(90_000, 30_000), Detail::Near);
        assert_eq!(send(300_000, 100_000), Detail::Exact);
        // 800 KB exceeds MOST_EXACT so the following frame drops to near; 2.5 MB drops immediately.
        assert_eq!(send(800_000, 260_000), Detail::Exact);
        assert_eq!(send(800_000, 30_000), Detail::Near);
        assert_eq!(send(2_500_000, 800_000), Detail::Near);
    }

    #[test]
    fn resolution_is_not_given_up_for_nothing() {
        let mut quality = enabled();
        let start = Instant::now();
        let sizes = (2_700_000, 900_000, chart as fn(u32) -> f64);
        run(&mut quality, start, PART, sizes, &link(10.0));
        // Because charts barely shrink at 1/2 resolution, downscaling backs off exponentially
        // (1 s, 2 s, 4 s, 8 s).
        let mut tries = Vec::new();
        for number in 1..400 {
            let now = start + FRAME * 4 * number;
            let (detail, encoded) = run(&mut quality, now, PART, sizes, &link(10.0));
            assert_eq!(detail, Detail::Near);
            if encoded > 1 {
                tries.push((now - start).as_secs());
            }
        }
        assert_eq!(tries, [0, 1, 3, 7, 15, 23]);
        // While scrolling or moving, even modest savings qualify.
        let moving = Change {
            moving: true,
            ..PART
        };
        let now = start + FRAME * 4 * 600;
        run(&mut quality, now, moving, sizes, &link(10.0));
        let sent = run(&mut quality, now + FRAME, moving, sizes, &link(10.0));
        assert_eq!(sent, (Detail::Coarse(2), 2));
    }

    #[test]
    fn small_changes_stay_sharp_where_each_takes_a_whole_image() {
        let mut quality = enabled();
        let now = Instant::now();
        let letter = Change {
            little: true,
            ..ALL
        };
        for number in 0..5 {
            // 90 ms each.
            let sizes = (2_700_000, 900_000, video as fn(u32) -> f64);
            let sent = run(
                &mut quality,
                now + FRAME * 6 * number,
                letter,
                sizes,
                &link(10.0),
            );
            assert_eq!(sent.0, Detail::Near);
        }
    }

    #[test]
    fn preferring_sharpness_lets_frames_take_longer() {
        let mut sharp = with_config(ScaleConfig {
            enabled: true,
            prefer: Preference::Sharpness,
            ..ScaleConfig::default()
        });
        let now = Instant::now();
        assert_eq!(
            run_motion(&mut sharp, now, 800_000, &link(10.0)),
            Detail::Near
        );
        // A lower max frame rate gives each frame a larger budget.
        let config = ScaleConfig {
            enabled: true,
            ..ScaleConfig::default()
        };
        let mut slow = Quality::new(config, Duration::from_millis(100));
        assert_eq!(
            run_motion(&mut slow, now, 900_000, &link(10.0)),
            Detail::Near
        );
    }
}
