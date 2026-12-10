//! Flow control: terminal throughput estimation and in-flight frame credit management.
//!
//! Each acknowledged fence provides a sample pairing the frame's payload size with its *service
//! time* (elapsed time from when the terminal could begin processing it — after both sending
//! and the previous frame's acknowledgment — until its fence arrived). A decayed weighted
//! least-squares fit models frame duration as `overhead + payload / throughput`. When payloads
//! are too uniform to separate intercept from slope, `overhead` retains its last valid estimate
//! and `throughput` fits the remainder.

use std::time::Duration;

const SAMPLES: usize = 32;
const DECAY: f64 = 0.9;

/// Initial per-command overhead prior (~0.2 ms, measured in Ghostty).
const OVERHEAD_PRIOR: f64 = 0.000_2;

const RTT_WEIGHT: f64 = 0.2;

/// Minimum samples before trusting throughput predictions (avoids reacting to one slow cold frame).
const MIN_SAMPLES: usize = 4;

/// A single frame taking >= 250 ms is slow enough to act on immediately without waiting for
/// `MIN_SAMPLES`.
const SLOW: f64 = 0.25;

#[derive(Debug, Clone, Copy, Default)]
struct Sample {
    payload: f64,
    raw: f64,
    service: f64,
    scaled: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct Estimates {
    samples: [Sample; SAMPLES],
    len: usize,
    next: usize,
    overhead: f64,
    separated: bool,
    throughput: Option<f64>,
    round_trip: Option<f64>,
}

impl Default for Estimates {
    fn default() -> Self {
        Self {
            samples: [Sample::default(); SAMPLES],
            len: 0,
            next: 0,
            overhead: OVERHEAD_PRIOR,
            separated: false,
            throughput: None,
            round_trip: None,
        }
    }
}

impl Estimates {
    #[expect(
        clippy::cast_precision_loss,
        reason = "byte counts in a statistical fit do not need exact integer precision"
    )]
    pub(crate) fn record(&mut self, payload: usize, raw: usize, service: Duration, scaled: bool) {
        self.samples[self.next] = Sample {
            payload: payload as f64,
            raw: raw.max(payload) as f64,
            service: service.as_secs_f64(),
            scaled,
        };
        self.next = (self.next + 1) % SAMPLES;
        self.len = (self.len + 1).min(SAMPLES);
        self.fit();
    }

    pub(crate) fn note_round_trip(&mut self, round_trip: Duration) {
        let seconds = round_trip.as_secs_f64();
        self.round_trip = Some(match self.round_trip {
            Some(smoothed) => smoothed + RTT_WEIGHT * (seconds - smoothed),
            None => seconds,
        });
    }

    fn weighted(&self) -> impl Iterator<Item = (Sample, f64)> + '_ {
        (0..self.len).map(move |age| {
            let index = (self.next + SAMPLES - 1 - age) % SAMPLES;
            (
                self.samples[index],
                DECAY.powi(i32::try_from(age).unwrap_or(i32::MAX)),
            )
        })
    }

    fn fit(&mut self) {
        let (mut sw, mut sx, mut sy, mut sxx, mut sxy) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for (sample, weight) in self.weighted() {
            sw += weight;
            sx += weight * sample.payload;
            sy += weight * sample.service;
            sxx += weight * sample.payload * sample.payload;
            sxy += weight * sample.payload * sample.service;
        }
        let (mean_x, mean_y) = (sx / sw, sy / sw);
        let variance = sxx / sw - mean_x * mean_x;
        // Require >10% coefficient of variation before separating intercept from slope.
        if self.len >= 4 && variance > 0.01 * mean_x * mean_x {
            let slope = (sxy / sw - mean_x * mean_y) / variance;
            let intercept = mean_y - slope * mean_x;
            if slope > 0.0 && intercept >= 0.0 {
                self.overhead = intercept;
                self.throughput = Some(1.0 / slope);
                self.separated = true;
                return;
            }
        }
        self.separated = false;
        let fastest = self
            .weighted()
            .map(|(sample, _)| sample.service)
            .fold(f64::INFINITY, f64::min);
        self.overhead = self.overhead.min(fastest * 0.5);
        let transfer = (mean_y - self.overhead).max(1e-6);
        self.throughput = (mean_x > 0.0).then(|| mean_x / transfer);
    }

    pub(crate) fn round_trip(&self) -> Option<Duration> {
        self.round_trip.map(Duration::from_secs_f64)
    }

    pub(crate) fn predict(&self, payload: f64) -> Option<f64> {
        self.throughput()
            .map(|throughput| self.overhead + payload / throughput)
    }

    pub(crate) fn throughput(&self) -> Option<f64> {
        let enough = self.len >= MIN_SAMPLES || self.is_slow();
        self.throughput.filter(|_| enough)
    }

    pub(crate) fn is_separated(&self) -> bool {
        self.separated
    }

    /// Upper-bound time estimate for `payload` assuming zero fixed overhead (worst-case
    /// scaling when all observed samples had similar sizes).
    pub(crate) fn at_most(&self, payload: f64) -> Option<f64> {
        let (mut bytes, mut seconds) = (0.0, 0.0);
        for (sample, weight) in self.weighted() {
            bytes += weight * sample.payload;
            seconds += weight * sample.service;
        }
        (bytes > 0.0 && self.len >= MIN_SAMPLES).then(|| payload * seconds / bytes)
    }

    pub(crate) fn is_slow(&self) -> bool {
        self.weighted().any(|(sample, _)| sample.service >= SLOW)
    }

    #[cfg(test)]
    pub(crate) fn overhead(&self) -> f64 {
        self.overhead
    }

    pub(crate) fn compression(&self) -> f64 {
        Self::ratio(self.weighted())
    }

    /// Compression ratio for scaled vs. native frames (downscaled frames lose flat runs and
    /// typically compress less well).
    pub(crate) fn compression_of(&self, scaled: bool) -> f64 {
        if self.weighted().any(|(sample, _)| sample.scaled == scaled) {
            Self::ratio(
                self.weighted()
                    .filter(|(sample, _)| sample.scaled == scaled),
            )
        } else {
            self.compression()
        }
    }

    fn ratio(samples: impl Iterator<Item = (Sample, f64)>) -> f64 {
        let (mut payload, mut raw) = (0.0, 0.0);
        for (sample, weight) in samples {
            payload += weight * sample.payload;
            raw += weight * sample.raw;
        }
        if raw > 0.0 {
            (payload / raw).min(1.0)
        } else {
            1.0
        }
    }
}

const MAX_CHOSEN: usize = 2;

/// In-flight frame credit limit: dynamically switches between 1 and 2 credits with hysteresis
/// so slow round-trips keep the pipeline fed without adding unnecessary latency on fast links.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Credits {
    fixed: Option<usize>,
    current: usize,
}

impl Credits {
    pub(crate) fn new(fixed: Option<usize>) -> Self {
        Self {
            fixed,
            current: fixed.unwrap_or(1).max(1),
        }
    }

    pub(crate) fn get(self) -> usize {
        self.current
    }

    pub(crate) fn max(self) -> usize {
        self.fixed.map_or(MAX_CHOSEN, |fixed| fixed.max(1))
    }

    pub(crate) fn update(&mut self, rtt: Duration, budget: Duration) {
        if self.fixed.is_some() {
            return;
        }
        if rtt > budget / 2 {
            self.current = MAX_CHOSEN;
        } else if rtt < budget / 3 {
            self.current = 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: f64 = 0.001;

    #[test]
    fn varied_payloads_separate_overhead_from_throughput() {
        let mut estimates = Estimates::default();
        assert_eq!(estimates.predict(1000.0), None);
        // 0.5 ms of overhead and 100 MB/s.
        for payload in [100_000_u32, 400_000, 50_000, 800_000, 200_000, 600_000] {
            let rtt = 0.0005 + f64::from(payload) / 100e6;
            let payload = payload as usize;
            estimates.record(payload, payload, Duration::from_secs_f64(rtt), false);
        }
        assert!(
            (estimates.overhead() - 0.5 * MS).abs() < 0.01 * MS,
            "{estimates:?}"
        );
        let throughput = estimates.throughput().unwrap();
        assert!((throughput - 100e6).abs() < 1e6, "{throughput}");
        let predicted = estimates.predict(1_000_000.0).unwrap();
        assert!((predicted - 10.5 * MS).abs() < 0.1 * MS, "{predicted}");
    }

    #[test]
    fn equal_payloads_keep_the_overhead_and_fit_the_throughput() {
        let mut estimates = Estimates::default();
        for _ in 0..10 {
            estimates.record(6_400_000, 6_400_000, Duration::from_secs_f64(0.0012), false);
            estimates.note_round_trip(Duration::from_secs_f64(0.0012));
        }
        assert!((estimates.overhead() - OVERHEAD_PRIOR).abs() < 1e-9);
        // 6.4 MB in a millisecond.
        let throughput = estimates.throughput().unwrap();
        assert!((throughput - 6.4e9).abs() < 1e7, "{throughput}");
        assert!((estimates.round_trip().unwrap().as_secs_f64() - 0.0012).abs() < 1e-9);
    }

    #[test]
    fn payloads_alike_bound_larger_frames_by_their_round_trip_per_byte() {
        let mut estimates = Estimates::default();
        assert_eq!(estimates.at_most(2e6), None);
        for _ in 0..8 {
            estimates.record(1_000_000, 1_000_000, Duration::from_millis(10), false);
        }
        assert!(!estimates.is_separated());
        let bound = estimates.at_most(2e6).unwrap();
        assert!((bound - 0.020).abs() < 1e-9, "{bound}");
    }

    #[test]
    fn the_overhead_never_exceeds_half_the_fastest_round_trip() {
        let mut estimates = Estimates::default();
        for _ in 0..MIN_SAMPLES {
            estimates.record(100, 100, Duration::from_micros(100), false);
        }
        assert!(estimates.overhead() <= 0.000_05);
        assert!(estimates.throughput().unwrap() > 0.0);
    }

    #[test]
    fn predictions_wait_for_enough_samples() {
        let mut estimates = Estimates::default();
        for _ in 1..MIN_SAMPLES {
            estimates.record(1000, 1000, Duration::from_millis(50), false);
            assert_eq!(estimates.predict(1000.0), None);
        }
        estimates.record(1000, 1000, Duration::from_millis(50), false);
        assert!(estimates.predict(1000.0).is_some());
    }

    #[test]
    fn one_frame_slow_enough_tells_of_a_slow_link() {
        let mut estimates = Estimates::default();
        // 1.8 MB in 3.5 s: about half a megabyte a second.
        estimates.record(1_800_000, 4_700_000, Duration::from_millis(3500), false);
        let throughput = estimates.throughput().expect("a prediction already");
        assert!((throughput - 514_000.0).abs() < 1000.0, "{throughput}");
        let predicted = estimates.predict(220_000.0).unwrap();
        assert!((predicted - 0.43).abs() < 0.01, "{predicted}");
    }

    #[test]
    fn newer_samples_count_more() {
        let mut estimates = Estimates::default();
        for _ in 0..SAMPLES {
            estimates.record(1_000_000, 1_000_000, Duration::from_millis(10), false);
            estimates.note_round_trip(Duration::from_millis(10));
        }
        let slow = estimates.throughput().unwrap();
        for _ in 0..10 {
            estimates.record(1_000_000, 1_000_000, Duration::from_millis(5), false);
            estimates.note_round_trip(Duration::from_millis(5));
        }
        let fast = estimates.throughput().unwrap();
        assert!(fast > slow * 1.5, "{slow} → {fast}");
        // The smoothed round trip has moved most of the way.
        let round_trip = estimates.round_trip().unwrap();
        assert!(round_trip < Duration::from_millis(6), "{round_trip:?}");
    }

    #[test]
    fn compression_is_the_ratio_of_payload_to_pixels() {
        let mut estimates = Estimates::default();
        assert!((estimates.compression() - 1.0).abs() < f64::EPSILON);
        estimates.record(250, 1000, Duration::from_millis(1), false);
        estimates.record(250, 1000, Duration::from_millis(1), false);
        assert!((estimates.compression() - 0.25).abs() < 1e-9);
    }

    #[test]
    fn credits_follow_round_trips_with_hysteresis() {
        let budget = Duration::from_micros(16_667);
        let mut credits = Credits::new(None);
        assert_eq!(credits.get(), 1);
        credits.update(Duration::from_millis(9), budget);
        assert_eq!(credits.get(), 2);
        credits.update(Duration::from_millis(7), budget);
        assert_eq!(credits.get(), 2, "between a third and a half: unchanged");
        credits.update(Duration::from_millis(5), budget);
        assert_eq!(credits.get(), 1);
        let mut fixed = Credits::new(Some(3));
        fixed.update(Duration::ZERO, budget);
        assert_eq!(fixed.get(), 3);
        assert_eq!(fixed.max(), 3);
        assert_eq!(credits.max(), 2);
        assert_eq!(Credits::new(Some(0)).max(), 1);
    }
}
