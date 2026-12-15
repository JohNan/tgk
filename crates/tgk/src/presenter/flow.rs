//! Flow control: terminal throughput estimation and in-flight frame credit management.
//!
//! Each acknowledged fence provides a sample pairing the frame's payload size with its *service
//! time* (elapsed time from when the terminal could begin processing it — after both sending
//! and the previous frame's acknowledgment — until its fence arrived). A decayed weighted
//! least-squares fit models frame duration as `overhead + payload / throughput`. When payloads
//! are too uniform to separate intercept from slope, `overhead` retains its last valid estimate
//! and `throughput` fits the remainder.
//!
//! Inline frames may cross a network, where any response takes at least a full round trip
//! regardless of frame size. Counting that round trip as service time would make every remote link
//! look too slow for any resolution. Inline frames therefore start with an opening query: its
//! response marks when the terminal reached the frame, so service time excludes
//! [latency](Estimates::latency), which is tracked separately to keep enough frames in flight to
//! fill the link.
//!
//! Because the opening chunk of a frame arrives together regardless of link speed, only the bytes
//! after it are timed, and small standalone frames cannot reveal throughput. When the link is still
//! busy with the previous frame, however, the whole frame is timed from the end of that previous
//! one, so consecutive small frames accumulate like a single large frame.
//!
//! An overestimated link self-corrects as frames queue up. An underestimated link is corrected by
//! frames that [prove](Estimates::prove) a higher speed, whatever their size.

use std::time::Duration;

use super::to_f64;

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

/// Initial bytes of a frame that arrive in a single chunk (matching what SSH servers read and
/// encrypt at once), so the opening query is answered no earlier than those bytes arrive.
const FIRST_BYTES: usize = 4 << 10;

/// Minimum payload size needed to measure link speed. One sample of at least this size is enough
/// without waiting for `MIN_SAMPLES`.
const TELLING_BYTES: f64 = 8192.0;

/// Floor on measured transfer time, in seconds, to account for timing jitter. Shorter apparent
/// durations are clamped to this value so they do not imply unrealistic throughput.
const JITTER: f64 = 0.005;

/// In-flight byte limit before link speed has been measured.
///
/// No further frame is sent while this many bytes are in flight (about 130 ms at 1 Mbit/s).
pub(crate) const MOST_UNMEASURED: usize = 16 << 10;

/// Smoothing weight when latency increases. Lower samples apply immediately because queuing and
/// jitter only ever add delay.
const LATENCY_RISE: f64 = 0.1;

/// Maximum wait behind earlier frames before a frame counts as late. Typical Wi-Fi jitter stays
/// below this threshold.
const TOLERABLE_WAIT: Duration = Duration::from_millis(25);

/// Consecutive late frames needed to conclude a queue has formed rather than transient jitter.
const QUEUED_AFTER: u32 = 4;

/// Initial in-flight frame limit before any wait times have been observed.
const INITIAL_WINDOW: usize = 4;

/// Maximum number of frames allowed in flight at once, whether chosen by the link or set via
/// [`Options::credits`](crate::Options::credits).
///
/// This is enough for 60 fps over a 500 ms round trip.
pub(crate) const MAX_IN_FLIGHT: usize = 32;

#[derive(Debug, Clone, Copy, Default)]
struct Sample {
    payload: f64,
    service: f64,
}

/// Timing of a frame's opening query response.
#[derive(Debug, Clone, Copy)]
struct Arrival {
    seconds: f64,
    /// Opening bytes that crossed the link before the query was answered.
    bytes: f64,
    /// Estimated link throughput (bytes/s) when this arrival was recorded.
    throughput: f64,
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
    /// True when frames cross a link and service-time samples exclude link latency.
    link: bool,
    /// Fastest observed arrival, slowly adjusted upward if baseline latency rises.
    quickest: Option<Arrival>,
    /// Accumulated bytes and time for consecutive small frames on a busy link.
    run: Sample,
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
            link: false,
            quickest: None,
            run: Sample::default(),
        }
    }
}

impl Estimates {
    /// Creates an estimator for a link whose frames are timed from when the terminal reaches them.
    pub(crate) fn of_link() -> Self {
        Self {
            link: true,
            ..Self::default()
        }
    }

    /// Records how long after sending a frame of `bytes` the terminal reached it. Only a frame sent
    /// with nothing ahead of it (`alone`) can raise the latency estimate; others may have been
    /// delayed by a queue.
    pub(crate) fn note_arrival(&mut self, bytes: usize, after: Duration, alone: bool) {
        let new = Arrival {
            seconds: after.as_secs_f64(),
            bytes: to_f64(bytes.min(FIRST_BYTES) as u64),
            throughput: self.throughput().unwrap_or(0.0),
        };
        self.quickest = match self.quickest {
            Some(mut known) if new.seconds > known.seconds => {
                if alone {
                    known.seconds += LATENCY_RISE * (new.seconds - known.seconds);
                }
                Some(known)
            }
            None if !alone => None,
            _ => Some(new),
        };
    }

    /// Estimated round-trip time of the link itself, excluding frame transfer and processing.
    pub(crate) fn latency(&self) -> Option<Duration> {
        let quickest = self.quickest?;
        // Use the higher of the current speed and the speed known when `quickest` arrived: the
        // link may have been faster back then than we knew, and any slowdown since did not affect
        // that earlier reply.
        let throughput = self.throughput().unwrap_or(0.0).max(quickest.throughput);
        let crossing = if throughput > 0.0 {
            quickest.bytes / throughput
        } else {
            0.0
        };
        // Cap the subtracted transfer time so a transiently slow link never reports zero latency.
        let trip = quickest.seconds - crossing.min(quickest.seconds / 2.0);
        Some(Duration::from_secs_f64(trip))
    }

    /// Returns whether a frame had to wait behind the previous one.
    ///
    /// `before` is how long before the previous frame finished this frame was sent. It counts as
    /// having waited only if `before` is longer than the quickest arrival so far plus a jitter
    /// margin. When in doubt this returns `false`, because timing a frame that did not wait from
    /// the end of the previous one would give a wrong speed.
    pub(crate) fn waited(&self, before: Duration) -> bool {
        let quickest = self.quickest.map(|arrival| arrival.seconds);
        quickest.is_some_and(|trip| before.as_secs_f64() >= trip + 2.0 * JITTER)
    }

    /// Estimated time for the opening chunk of a `bytes`-sized frame to cross the link.
    /// The terminal starts processing the frame only after these bytes arrive.
    pub(crate) fn opening(&self, bytes: usize) -> Duration {
        let first = to_f64(bytes.min(FIRST_BYTES) as u64);
        let takes = self.throughput().map(|throughput| first / throughput);
        takes
            .and_then(|takes| Duration::try_from_secs_f64(takes).ok())
            .unwrap_or_default()
    }

    /// Records a completed frame of `payload` bytes with terminal `service` time. Over a link,
    /// `service` is measured from when the terminal reached the frame, or from the previous frame's
    /// completion if the link was `busy` with it.
    pub(crate) fn record(&mut self, payload: usize, service: Duration, busy: bool) {
        let mut sample = Sample {
            payload: to_f64(payload as u64),
            service: service.as_secs_f64(),
        };
        if self.link {
            let run = std::mem::take(&mut self.run);
            if busy {
                sample.payload += run.payload;
                sample.service += run.service;
            }
            if sample.payload < TELLING_BYTES {
                // Keep accumulating in case consecutive busy frames add up to a usable sample.
                self.run = if busy { sample } else { Sample::default() };
                return;
            }
            if !busy {
                sample.payload -= to_f64(FIRST_BYTES as u64);
            }
            sample.service = sample.service.max(JITTER);
        }
        self.push(sample);
    }

    fn push(&mut self, sample: Sample) {
        self.samples[self.next] = sample;
        self.next = (self.next + 1) % SAMPLES;
        self.len = (self.len + 1).min(SAMPLES);
        self.fit();
    }

    /// Resets the throughput estimate if an idle-link frame proves the link is faster.
    ///
    /// A frame of `bytes` was sent while the link was idle and finished in `after`, so transfer
    /// took at most `after` minus latency. If that implies a faster link than currently estimated,
    /// the old estimate is dropped and starts over from this frame.
    pub(crate) fn prove(&mut self, bytes: usize, after: Duration) {
        let (Some(known), Some(latency)) = (self.throughput(), self.latency()) else {
            return;
        };
        let sample = Sample {
            payload: to_f64(bytes as u64),
            service: after.saturating_sub(latency).as_secs_f64().max(JITTER),
        };
        if sample.payload / sample.service > known {
            self.len = 0;
            self.push(sample);
        }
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
        // Require >10% coefficient of variation before separating intercept from slope. Skip this
        // on a link, where per-frame overhead is negligible and a speed change could be misread as
        // overhead.
        if !self.link && self.len >= 4 && variance > 0.01 * mean_x * mean_x {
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
        let enough = self.link || self.len >= MIN_SAMPLES || self.is_slow();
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

    fn is_slow(&self) -> bool {
        self.weighted().any(|(sample, _)| sample.service >= SLOW)
    }

    #[cfg(test)]
    pub(crate) fn overhead(&self) -> f64 {
        self.overhead
    }

    /// Builds link estimates calibrated to `throughput` bytes per second.
    #[cfg(test)]
    pub(crate) fn measured(throughput: f64) -> Self {
        let mut estimates = Self::of_link();
        let least = (TELLING_BYTES / throughput).max(2.0 * JITTER);
        for seconds in [2.0, 6.0, 1.0, 4.0, 8.0].map(|times| times * least) {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "test sizes"
            )]
            let bytes = (throughput * seconds).ceil() as usize;
            let service = Duration::from_secs_f64(OVERHEAD_PRIOR + seconds);
            estimates.record(bytes, service, true);
        }
        estimates
    }
}

/// Congestion window controlling how many frames may be in flight over a link at once.
///
/// Frames are paced so each arrives just as the link becomes idle. If several consecutive frames
/// still end up waiting behind earlier ones (for example, on terminals that process images in
/// bursts), halving the window prevents queues and display lag from building up. Growing the window
/// by one for each on-time frame keeps high-latency links filled.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Window {
    frames: usize,
    /// Consecutive late frames since the last on-time frame.
    late: u32,
    /// Sequence number of the newest frame in flight when the window was last halved. Earlier
    /// frames were sent under the old window and are ignored when deciding the next cut.
    cut_at: u64,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            frames: INITIAL_WINDOW,
            late: 0,
            cut_at: 0,
        }
    }
}

impl Window {
    /// Returns the current in-flight frame limit: enough frames to cover `latency` plus jitter at
    /// one frame per `interval`, plus two extra (one in transit and one encoding), capped by the
    /// congestion window.
    pub(crate) fn get(self, latency: Duration, interval: Duration) -> usize {
        let trip = latency + TOLERABLE_WAIT;
        let needed = trip.as_nanos().div_ceil(interval.as_nanos().max(1));
        usize::try_from(needed)
            .unwrap_or(MAX_IN_FLIGHT)
            .saturating_add(2)
            .min(self.frames)
    }

    /// Updates the window after frame `seq` waited `wait` behind earlier frames, given `newest` as
    /// the latest sequence number sent so far.
    pub(crate) fn note_wait(&mut self, seq: u64, newest: u64, wait: Duration) {
        if wait <= TOLERABLE_WAIT {
            self.late = 0;
            self.frames = (self.frames + 1).min(MAX_IN_FLIGHT);
        } else if seq > self.cut_at {
            self.late += 1;
            if self.late >= QUEUED_AFTER {
                self.late = 0;
                self.frames = (self.frames / 2).max(1);
                self.cut_at = newest;
            }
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
            estimates.record(payload, Duration::from_secs_f64(rtt), false);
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
            estimates.record(6_400_000, Duration::from_secs_f64(0.0012), false);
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
            estimates.record(1_000_000, Duration::from_millis(10), false);
        }
        assert!(!estimates.is_separated());
        let bound = estimates.at_most(2e6).unwrap();
        assert!((bound - 0.020).abs() < 1e-9, "{bound}");
    }

    #[test]
    fn the_overhead_never_exceeds_half_the_fastest_round_trip() {
        let mut estimates = Estimates::default();
        for _ in 0..MIN_SAMPLES {
            estimates.record(100, Duration::from_micros(100), false);
        }
        assert!(estimates.overhead() <= 0.000_05);
        assert!(estimates.throughput().unwrap() > 0.0);
    }

    #[test]
    fn predictions_wait_for_enough_samples() {
        let mut estimates = Estimates::default();
        for _ in 1..MIN_SAMPLES {
            estimates.record(1000, Duration::from_millis(50), false);
            assert_eq!(estimates.predict(1000.0), None);
        }
        estimates.record(1000, Duration::from_millis(50), false);
        assert!(estimates.predict(1000.0).is_some());
    }

    #[test]
    fn one_frame_slow_enough_tells_of_a_slow_link() {
        let mut estimates = Estimates::default();
        // 1.8 MB in 3.5 s: about half a megabyte a second.
        estimates.record(1_800_000, Duration::from_millis(3500), false);
        let throughput = estimates.throughput().expect("a prediction already");
        assert!((throughput - 514_000.0).abs() < 1000.0, "{throughput}");
        let predicted = estimates.predict(220_000.0).unwrap();
        assert!((predicted - 0.43).abs() < 0.01, "{predicted}");
    }

    #[test]
    fn one_frame_tells_the_speed_of_a_link() {
        // 100 KB in 10 ms, measured without the round trip.
        let mut link = Estimates::of_link();
        link.record(100_000, Duration::from_millis(10), false);
        let throughput = link.throughput().expect("a prediction already");
        assert!((throughput - 10e6).abs() < 0.5e6, "{throughput}");
        // Small frames arrive in one chunk and cannot measure throughput, no matter how many are
        // sent.
        let mut unsure = Estimates::of_link();
        for estimates in [&mut link, &mut unsure] {
            for _ in 0..SAMPLES {
                estimates.record(3000, Duration::from_micros(20), false);
            }
        }
        assert_eq!(unsure.throughput(), None);
        assert_eq!(link.throughput(), Some(throughput));
    }

    #[test]
    fn answers_that_arrive_together_do_not_mean_an_infinite_speed() {
        for busy in [false, true] {
            let mut link = Estimates::of_link();
            link.record(10_000, Duration::from_micros(3), busy);
            let throughput = link.throughput().unwrap();
            assert!((1e6..2.5e6).contains(&throughput), "{throughput}");
        }
    }

    #[test]
    fn small_frames_tell_the_speed_of_a_busy_link() {
        // 3 KB each at 100 KB/s, each sent while the previous frame is still in flight.
        let mut link = Estimates::of_link();
        let ms = Duration::from_millis;
        for _ in 0..2 {
            link.record(3000, ms(30), true);
            assert_eq!(link.throughput(), None, "too little so far");
        }
        link.record(3000, ms(30), true);
        let throughput = link.throughput().expect("enough together");
        assert!((throughput - 100e3).abs() < 2e3, "{throughput}");
        // A pause in between ends the run.
        let mut link = Estimates::of_link();
        for busy in [true, true, false, true, true] {
            link.record(3000, ms(30), busy);
        }
        assert_eq!(link.throughput(), None);
    }

    #[test]
    fn small_frames_prove_that_a_link_is_not_as_slow_as_it_seemed() {
        let ms = Duration::from_millis;
        // 4 KB takes ~41 ms out of the 121 ms until the opening query is answered.
        let slow = || {
            let mut estimates = Estimates::measured(100e3);
            estimates.note_arrival(5000, ms(121), true);
            estimates
        };
        let throughput = |estimates: &Estimates| estimates.throughput().unwrap();
        // 5 KB frames that still take 50 ms beyond the round trip do not raise the estimate.
        let mut same = slow();
        same.prove(5000, ms(131));
        assert!((throughput(&same) - 100e3).abs() < 2e3, "{same:?}");
        // Once they finish almost immediately, the estimate rises quickly.
        let mut faster = slow();
        for _ in 0..30 {
            faster.note_arrival(5000, ms(81), false);
            faster.prove(5000, ms(82));
        }
        assert!(throughput(&faster) > 700e3, "{faster:?}");
        // No matter how many arrive, small frames cannot prove a rate above the jitter floor.
        for _ in 0..1000 {
            faster.prove(5000, ms(80));
            faster.prove(500, ms(80));
        }
        assert!(throughput(&faster) < 1.1e6, "{faster:?}");
    }

    #[test]
    fn latency_goes_by_what_is_known_of_the_link_now() {
        let ms = Duration::from_millis;
        let is_about = |estimates: &Estimates, expected: u64| {
            let latency = estimates.latency().unwrap();
            assert!(latency.abs_diff(ms(expected)) < ms(2), "{latency:?}");
        };
        // 80 ms round trip, plus ~41 ms to transfer the first 4 KB.
        let mut estimates = Estimates::measured(100e3);
        estimates.note_arrival(50_000, ms(121), true);
        is_about(&estimates, 80);
        // When the link speeds up, latency briefly looks lower until throughput catches up.
        estimates.note_arrival(50_000, ms(81), false);
        is_about(&estimates, 41);
        for _ in 0..SAMPLES {
            estimates.record(50_000, ms(5), true);
        }
        is_about(&estimates, 80);
        // When a tiny frame takes nearly as long as a large one, the delay is round-trip latency
        // rather than bandwidth.
        let mut estimates = Estimates::measured(100e3);
        estimates.note_arrival(200, ms(30), true);
        estimates.note_arrival(50_000, ms(31), true);
        is_about(&estimates, 29);
    }

    #[test]
    fn frames_that_may_only_have_been_delayed_did_not_wait() {
        let ms = Duration::from_millis;
        let mut estimates = Estimates::measured(100e3);
        assert!(!estimates.waited(ms(500)), "latency is not known");
        // With a 30 ms quickest arrival and a 10 ms jitter margin, a frame sent 39 ms before the
        // previous one finished does not count as having waited, while one sent 41 ms before does.
        estimates.note_arrival(50_000, ms(30), true);
        assert!(!estimates.waited(ms(39)));
        assert!(estimates.waited(ms(41)));
    }

    #[test]
    fn latency_falls_at_once_and_rises_slowly() {
        let mut estimates = Estimates::of_link();
        assert_eq!(estimates.latency(), None);
        let ms = Duration::from_millis;
        estimates.note_arrival(0, ms(80), true);
        estimates.note_arrival(0, ms(40), false);
        assert_eq!(estimates.latency(), Some(ms(40)));
        // Frames sent behind others may have queued, so they do not raise latency.
        estimates.note_arrival(0, ms(100), false);
        assert_eq!(estimates.latency(), Some(ms(40)));
        // A single jitter spike barely shifts latency, while a sustained slower route moves it over
        // time.
        estimates.note_arrival(0, ms(100), true);
        assert_eq!(estimates.latency(), Some(ms(46)));
        for _ in 0..40 {
            estimates.note_arrival(0, ms(100), true);
        }
        let settled = estimates.latency().unwrap();
        assert!(settled > ms(98), "{settled:?}");
    }

    #[test]
    fn the_window_grows_while_frames_do_not_wait_and_halves_when_they_do() {
        let ms = Duration::from_millis;
        let mut window = Window::default();
        // A 160 ms round trip plus 25 ms tolerable wait covers 12 frames at 62.5 fps (+ 2 = 14).
        let get = |window: Window| window.get(ms(160), ms(16));
        assert_eq!(get(window), 4);
        for seq in 1..=20 {
            window.note_wait(seq, seq + 3, ms(5));
        }
        assert_eq!((window.frames, get(window)), (24, 14));
        assert_eq!(window.get(ms(1), ms(16)), 4, "no more than the link needs");
        // Fewer than QUEUED_AFTER late frames look like jitter.
        for seq in 21..=23 {
            window.note_wait(seq, seq + 3, ms(80));
        }
        window.note_wait(24, 27, ms(10));
        assert_eq!(window.frames, 25);
        // Enough late frames in a row trigger a cut; frames already in flight before the cut do not
        // trigger another.
        for seq in 25..=34 {
            window.note_wait(seq, 34, ms(80));
        }
        assert_eq!(window.frames, 12);
        for seq in 35..80 {
            window.note_wait(seq, seq, ms(200));
        }
        assert_eq!(get(window), 1, "always one");
    }

    #[test]
    fn newer_samples_count_more() {
        let mut estimates = Estimates::default();
        for _ in 0..SAMPLES {
            estimates.record(1_000_000, Duration::from_millis(10), false);
            estimates.note_round_trip(Duration::from_millis(10));
        }
        let slow = estimates.throughput().unwrap();
        for _ in 0..10 {
            estimates.record(1_000_000, Duration::from_millis(5), false);
            estimates.note_round_trip(Duration::from_millis(5));
        }
        let fast = estimates.throughput().unwrap();
        assert!(fast > slow * 1.5, "{slow} → {fast}");
        // The smoothed round trip has moved most of the way.
        let round_trip = estimates.round_trip().unwrap();
        assert!(round_trip < Duration::from_millis(6), "{round_trip:?}");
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
