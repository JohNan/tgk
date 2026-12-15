//! Dynamic resolution scaling controller.
//!
//! Predicts frame transfer time across a discrete ladder of scales using the presenter's
//! throughput/overhead estimates, choosing the highest scale that fits the frame budget. Steps
//! down immediately on heavy full-res overruns (or after 2 consecutive overruns) and steps back
//! up one rung at a time after 250 ms of comfortable headroom to avoid oscillation.
//!
//! This controller is for local terminals, which receive raw pixels. Over a link, encoded frame
//! sizes vary too much to predict in advance, so detail is [chosen after encoding](super::quality).

use std::fmt;
use std::time::{Duration, Instant};

use super::flow::Estimates;

pub(crate) const LADDER: [f64; 6] = [1.0, 0.85, 0.7, 0.5, 0.35, 0.25];
pub(crate) const HEAVY: f64 = 0.5;
const TARGET: f64 = 0.8;
const COMFORTABLE: f64 = 0.6;
const STEP_UP_AFTER: Duration = Duration::from_millis(250);
const TRY_AFTER: Duration = Duration::from_secs(1);

/// Idle delay before sharpening a downscaled surface back to native resolution.
pub(crate) const REFINE_AFTER: Duration = Duration::from_millis(120);

/// Trade-off preference when the terminal cannot sustain full resolution at the target FPS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Preference {
    /// Prioritize frame rate by reducing resolution as soon as frames miss the target FPS (or drop
    /// below 20 FPS when pixels are sent inline, such as over SSH).
    #[default]
    Smoothness,
    /// Prioritize crispness by allowing FPS to fall to a quarter of the target before scaling down
    /// (or to 10 FPS when pixels are sent inline).
    Sharpness,
}

impl fmt::Display for Preference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Smoothness => "smoothness",
            Self::Sharpness => "sharpness",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ScaleConfig {
    pub(crate) enabled: bool,
    pub(crate) min_scale: f64,
    pub(crate) prefer: Preference,
}

pub(crate) const DEFAULT_MIN_SCALE: f64 = 0.35;

impl Default for ScaleConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_scale: DEFAULT_MIN_SCALE,
            prefer: Preference::Smoothness,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct FrameCost {
    pub(crate) full: f64,
    pub(crate) image: f64,
    pub(crate) damage: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rise {
    /// Next rung fits comfortably (`<= 60%` of budget).
    Comfortable,
    /// Next rung fits worst-case upper bound when samples haven't separated overhead vs. throughput yet.
    Worth,
}

impl Rise {
    fn after(self) -> Duration {
        match self {
            Self::Comfortable => STEP_UP_AFTER,
            Self::Worth => TRY_AFTER,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Scaler {
    config: ScaleConfig,
    rung: usize,
    over: u32,
    rising: Option<(Rise, Instant)>,
    changes: u64,
}

impl Scaler {
    pub(crate) fn new(config: ScaleConfig) -> Self {
        Self {
            config,
            rung: 0,
            over: 0,
            rising: None,
            changes: 0,
        }
    }

    pub(crate) fn scale(&self) -> f64 {
        LADDER[self.rung]
    }

    #[cfg(test)]
    pub(crate) fn changes(&self) -> u64 {
        self.changes
    }

    fn lowest(&self) -> usize {
        LADDER
            .iter()
            .rposition(|&scale| scale >= self.config.min_scale - 1e-9)
            .unwrap_or(0)
    }

    fn budget(&self, interval: Duration) -> f64 {
        let interval = interval.as_secs_f64();
        match self.config.prefer {
            Preference::Smoothness => interval,
            Preference::Sharpness => interval * 4.0,
        }
    }

    fn payload(rung: usize, cost: FrameCost) -> f64 {
        if rung == 0 {
            cost.full
        } else {
            cost.image * LADDER[rung] * LADDER[rung]
        }
    }

    fn predict(rung: usize, cost: FrameCost, estimates: &Estimates) -> Option<f64> {
        estimates.predict(Self::payload(rung, cost))
    }

    pub(crate) fn choose(
        &mut self,
        now: Instant,
        cost: FrameCost,
        estimates: &Estimates,
        interval: Duration,
    ) -> f64 {
        if !self.config.enabled {
            return self.set(0);
        }
        let budget = self.budget(interval);
        if estimates.throughput().is_none() {
            return self.set(0);
        }
        let current = Self::predict(self.rung, cost, estimates).unwrap_or(0.0);
        if current > budget {
            self.over += 1;
            let heavy_at_full = self.rung == 0 && cost.damage >= HEAVY;
            if self.over >= 2 || heavy_at_full {
                self.over = 0;
                self.rising = None;
                return self.set(
                    self.fitting(self.rung, cost, estimates, budget)
                        .max(self.rung),
                );
            }
        } else {
            self.over = 0;
        }
        if self.rung > 0 {
            let above = self.rung - 1;
            let fits = |seconds: Option<f64>, most| seconds.is_some_and(|seconds| seconds <= most);
            let rise = if fits(Self::predict(above, cost, estimates), COMFORTABLE * budget) {
                Some(Rise::Comfortable)
            } else if !estimates.is_separated()
                && fits(estimates.at_most(Self::payload(above, cost)), budget)
            {
                Some(Rise::Worth)
            } else {
                None
            };
            let Some(rise) = rise else {
                self.rising = None;
                return self.scale();
            };
            // Waiting for another reason starts the wait again.
            let since = self
                .rising
                .filter(|&(waiting, _)| waiting == rise)
                .map_or(now, |(_, since)| since);
            if now.saturating_duration_since(since) >= rise.after() {
                self.rising = None;
                return self.set(above);
            }
            self.rising = Some((rise, since));
        }
        self.scale()
    }

    /// The largest scale from rung `from` down that fits in `budget` with room to spare, or
    /// else the lowest allowed.
    fn fitting(&self, from: usize, cost: FrameCost, estimates: &Estimates, budget: f64) -> usize {
        let lowest = self.lowest();
        (from..=lowest)
            .find(|&rung| {
                Self::predict(rung, cost, estimates)
                    .is_some_and(|seconds| seconds <= TARGET * budget)
            })
            .unwrap_or(lowest)
    }

    /// Resets to full resolution, such as on a refinement frame.
    pub(crate) fn reset(&mut self) {
        self.set(0);
        self.over = 0;
        self.rising = None;
    }

    fn set(&mut self, rung: usize) -> f64 {
        if rung != self.rung {
            self.changes += 1;
            self.rung = rung;
        }
        self.scale()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Duration = Duration::from_micros(16_667);

    /// Estimates for a link of `throughput` bytes per second and an overhead of 0.2 ms.
    fn link(throughput: f64) -> Estimates {
        let mut estimates = Estimates::default();
        for payload in [
            1_000_000.0_f64,
            3_000_000.0,
            2_000_000.0,
            4_000_000.0,
            500_000.0,
        ] {
            let seconds = 0.000_2 + payload / throughput;
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "test sizes"
            )]
            let bytes = payload as usize;
            estimates.record(bytes, Duration::from_secs_f64(seconds), false);
        }
        estimates
    }

    /// A full-motion frame of a 1600×1000 surface as RGB.
    fn motion() -> FrameCost {
        FrameCost {
            full: 4_800_000.0,
            image: 4_800_000.0,
            damage: 1.0,
        }
    }

    fn enabled() -> ScaleConfig {
        ScaleConfig {
            enabled: true,
            ..ScaleConfig::default()
        }
    }

    #[test]
    fn disabled_or_unmeasured_controllers_stay_at_full_resolution() {
        let now = Instant::now();
        let slow = link(10e6);
        let mut off = Scaler::new(ScaleConfig::default());
        assert!((off.choose(now, motion(), &slow, FRAME) - 1.0).abs() < f64::EPSILON);
        let mut unmeasured = Scaler::new(enabled());
        let scale = unmeasured.choose(now, motion(), &Estimates::default(), FRAME);
        assert!((scale - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn heavy_damage_steps_down_at_once_to_a_scale_that_fits() {
        // 70 MB/s, as inline data into Ghostty: a full frame takes 69 ms against 16.7 ms.
        let estimates = link(70e6);
        let mut scaler = Scaler::new(enabled());
        let scale = scaler.choose(Instant::now(), motion(), &estimates, FRAME);
        // 0.35² × 4.8 MB = 0.59 MB takes 8.6 ms, within 0.8 of the budget; 0.5 takes 17 ms.
        assert!((scale - 0.35).abs() < 1e-9, "{scale}");
    }

    #[test]
    fn the_minimum_scale_bounds_the_step_down() {
        let estimates = link(5e6);
        let mut scaler = Scaler::new(ScaleConfig {
            min_scale: 0.5,
            ..enabled()
        });
        let scale = scaler.choose(Instant::now(), motion(), &estimates, FRAME);
        assert!((scale - 0.5).abs() < 1e-9, "{scale}");
    }

    #[test]
    fn light_damage_steps_down_after_two_frames() {
        let estimates = link(70e6);
        let light = FrameCost {
            damage: 0.3,
            ..motion()
        };
        let mut scaler = Scaler::new(enabled());
        let now = Instant::now();
        assert!((scaler.choose(now, light, &estimates, FRAME) - 1.0).abs() < 1e-9);
        assert!(scaler.choose(now + FRAME, light, &estimates, FRAME) < 1.0);
    }

    #[test]
    fn steps_up_one_rung_after_a_quarter_second_of_comfort() {
        let mut scaler = Scaler::new(enabled());
        let start = Instant::now();
        scaler.choose(start, motion(), &link(70e6), FRAME);
        assert!((scaler.scale() - 0.35).abs() < 1e-9);
        // The link becomes fast enough for full resolution.
        let fast = link(2e9);
        let mut now = start;
        let mut chosen = Vec::new();
        for _ in 0..80 {
            now += FRAME;
            chosen.push(scaler.choose(now, motion(), &fast, FRAME));
        }
        // One rung per 250 ms, fifteen frames: the comfort starts with the first fast frame,
        // and again with the frame after each step.
        let at = |frame: usize| chosen[frame - 1];
        assert!((at(15) - 0.35).abs() < 1e-9, "{chosen:?}");
        assert!((at(16) - 0.5).abs() < 1e-9, "{chosen:?}");
        assert!((at(31) - 0.5).abs() < 1e-9, "{chosen:?}");
        assert!((at(32) - 0.7).abs() < 1e-9, "{chosen:?}");
        assert!((at(48) - 0.85).abs() < 1e-9, "{chosen:?}");
        assert!((at(64) - 1.0).abs() < 1e-9, "{chosen:?}");
        assert!((at(80) - 1.0).abs() < 1e-9, "{chosen:?}");
        assert_eq!(scaler.changes(), 5);
    }

    /// Estimates from `count` frames of `payload` bytes that each took `seconds`: all of one
    /// size.
    fn alike(payload: usize, seconds: f64, count: usize) -> Estimates {
        let mut estimates = Estimates::default();
        for _ in 0..count {
            estimates.record(payload, Duration::from_secs_f64(seconds), false);
        }
        estimates
    }

    #[test]
    fn a_rung_that_fits_at_most_is_tried_after_a_second() {
        // At 120 MB/s full motion steps down to half resolution, where it fits.
        let start = Instant::now();
        let mut scaler = Scaler::new(enabled());
        scaler.choose(start, motion(), &link(120e6), FRAME);
        assert!((scaler.scale() - 0.5).abs() < 1e-9, "{}", scaler.scale());
        // Frames of 1.2 MB, each taking 6 ms: alike, so the rung above, 2.35 MB, costs at most
        // 11.8 ms, within the budget but not comfortably.
        let alike = alike(1_200_000, 0.006, 32);
        assert!(!alike.is_separated());
        let mut now = start;
        let mut chosen = Vec::new();
        for _ in 0..61 {
            now += FRAME;
            chosen.push(scaler.choose(now, motion(), &alike, FRAME));
        }
        // A second from the first such frame: one rung up, to 0.7.
        assert!((chosen[59] - 0.5).abs() < 1e-9, "{chosen:?}");
        assert!((chosen[60] - 0.7).abs() < 1e-9, "{chosen:?}");
        // Told apart, at 180 MB/s, the rung above is predicted at 13.3 ms: the rung stays.
        let mut told = Scaler::new(enabled());
        told.choose(start, motion(), &link(120e6), FRAME);
        let separated = link(180e6);
        assert!(separated.is_separated());
        for frame in 1..=120 {
            let at = start + FRAME * frame;
            let scale = told.choose(at, motion(), &separated, FRAME);
            assert!((scale - 0.5).abs() < 1e-9, "frame {frame}: {scale}");
        }
    }

    #[test]
    fn a_steady_link_settles_without_oscillating() {
        // At 140 MB/s a full frame takes 34 ms: two budgets.
        let estimates = link(140e6);
        let mut scaler = Scaler::new(enabled());
        let mut now = Instant::now();
        for _ in 0..600 {
            now += FRAME;
            scaler.choose(now, motion(), &estimates, FRAME);
        }
        // 0.5 takes 8.8 ms (within 0.8 of the budget); 0.7 would take 17 ms: never comfortable.
        assert!((scaler.scale() - 0.5).abs() < 1e-9);
        assert_eq!(scaler.changes(), 1, "one step down, then steady");
    }

    #[test]
    fn sharpness_lets_the_frame_rate_fall_first() {
        // A full frame takes 34 ms: two budgets, but within four.
        let estimates = link(140e6);
        let mut scaler = Scaler::new(ScaleConfig {
            prefer: Preference::Sharpness,
            ..enabled()
        });
        let mut now = Instant::now();
        for _ in 0..10 {
            now += FRAME;
            assert!((scaler.choose(now, motion(), &estimates, FRAME) - 1.0).abs() < 1e-9);
        }
        // Slower than a quarter of the frame rate needs: then the resolution drops.
        let slow = link(30e6);
        assert!(scaler.choose(now + FRAME, motion(), &slow, FRAME) < 1.0);
    }

    #[test]
    fn resetting_returns_to_full_resolution() {
        let mut scaler = Scaler::new(enabled());
        scaler.choose(Instant::now(), motion(), &link(70e6), FRAME);
        scaler.reset();
        assert!((scaler.scale() - 1.0).abs() < f64::EPSILON);
        assert_eq!(scaler.changes(), 2);
        assert_eq!(Preference::Sharpness.to_string(), "sharpness");
    }
}
