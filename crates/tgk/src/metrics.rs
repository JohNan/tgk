//! Per-frame performance metrics and rolling window summaries for the HUD and `tg bench`.

use std::time::{Duration, Instant};

use crate::presenter::Strategy;
use crate::transport::Transport;

/// Maximum number of recent frames retained in each surface's ring buffer.
const CAPACITY: usize = 512;

/// Timing and throughput statistics for a single presented frame.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct FrameRecord {
    /// 1-based sequence number of the frame on its surface.
    pub seq: u64,
    /// Timestamp when the frame was emitted to the terminal.
    pub sent_at: Instant,
    /// Time spent encoding the frame (damage refinement, downscaling, staging, and escape generation).
    pub encode: Duration,
    /// Total escape-sequence bytes written to the terminal stream.
    pub bytes: usize,
    /// Pixel payload bytes transferred (via shared memory, temp file, or inline data).
    pub payload: usize,
    /// Number of pixels transmitted (at the encoded resolution).
    pub pixels: u64,
    /// Resolution scale factor (`1.0` at native resolution, lower when dynamically scaled).
    pub scale: f64,
    /// Presentation strategy used for this frame.
    pub strategy: Strategy,
    /// Round-trip latency from frame emission to fence acknowledgment, once received. Stays
    /// `None` for rejected frames.
    pub rtt: Option<Duration>,
    /// `true` if the terminal rejected any of the frame's graphics commands, so the frame may not
    /// be on screen.
    pub rejected: bool,
}

/// Ring buffer of recent [`FrameRecord`]s and lifetime counters for a surface.
#[derive(Debug, Clone)]
pub struct Metrics {
    records: Vec<FrameRecord>,
    next: usize,
    received: u64,
    sent: u64,
    transport: Transport,
}

/// Aggregated performance metrics over a rolling time window.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct Summary {
    /// Number of frames sent within the window.
    pub frames: usize,
    /// Average presented frames per second, excluding rejected frames.
    pub fps: f64,
    /// Mean engine encoding time per frame.
    pub encode_mean: Duration,
    /// Maximum engine encoding time observed in the window.
    pub encode_max: Duration,
    /// Median (p50) terminal fence round-trip time.
    pub rtt_p50: Option<Duration>,
    /// 95th-percentile terminal fence round-trip time.
    pub rtt_p95: Option<Duration>,
    /// Pixel payload throughput in bytes per second.
    pub payload_per_second: f64,
    /// Terminal stream throughput in bytes per second.
    pub bytes_per_second: f64,
    /// Mean pixels transmitted per frame.
    pub pixels_per_frame: f64,
    /// Resolution scale factor of the most recent frame.
    pub scale: f64,
    /// Presentation strategy of the most recent frame.
    pub strategy: Option<Strategy>,
}

impl Summary {
    /// Computes the nearest-rank `percent`th percentile from a sorted slice of durations.
    ///
    /// Returns `None` if `sorted` is empty.
    #[must_use]
    pub fn percentile(sorted: &[Duration], percent: usize) -> Option<Duration> {
        let rank = (sorted.len() * percent).div_ceil(100).max(1);
        sorted.get(rank - 1).copied()
    }
}

impl Metrics {
    pub(crate) fn new(transport: Transport) -> Self {
        Self {
            records: Vec::with_capacity(CAPACITY),
            next: 0,
            received: 0,
            sent: 0,
            transport,
        }
    }

    /// Active pixel transport for this surface.
    #[must_use]
    pub fn transport(&self) -> Transport {
        self.transport
    }

    /// Total frames received from the renderer since the surface opened.
    #[must_use]
    pub fn received(&self) -> u64 {
        self.received
    }

    /// Total frames actually sent to the terminal.
    ///
    /// May be lower than [`Metrics::received`] when backpressure coalesces queued frames.
    #[must_use]
    pub fn sent(&self) -> u64 {
        self.sent
    }

    pub(crate) fn frame_received(&mut self) {
        self.received += 1;
    }

    pub(crate) fn record(&mut self, record: FrameRecord) {
        self.sent += 1;
        if self.records.len() < CAPACITY {
            self.records.push(record);
        } else {
            self.records[self.next] = record;
            self.next = (self.next + 1) % CAPACITY;
        }
    }

    // The terminal acknowledges the fences of rejected frames too, so skip those.
    pub(crate) fn answered(&mut self, seq: u64, rtt: Duration) {
        if let Some(record) = self.record_mut(seq)
            && !record.rejected
        {
            record.rtt = Some(rtt);
        }
    }

    pub(crate) fn rejected(&mut self, seq: u64) {
        if let Some(record) = self.record_mut(seq) {
            record.rejected = true;
        }
    }

    // Search newest-first because the terminal usually replies quickly.
    fn record_mut(&mut self, seq: u64) -> Option<&mut FrameRecord> {
        let (newer, older) = self.records.split_at_mut(self.next);
        newer
            .iter_mut()
            .rev()
            .chain(older.iter_mut().rev())
            .find(|record| record.seq == seq)
    }

    /// Iterates over retained frame records from oldest to newest.
    pub fn records(&self) -> impl Iterator<Item = &FrameRecord> {
        let (newer, older) = self.records.split_at(self.next);
        older.iter().chain(newer)
    }

    /// Computes a [`Summary`] over frames sent within `window` preceding `now`.
    #[must_use]
    pub fn summary(&self, now: Instant, window: Duration) -> Summary {
        let since = now.checked_sub(window).unwrap_or(now);
        let (mut frames, mut rejected) = (0_usize, 0_usize);
        let (mut encode, mut encode_max) = (Duration::ZERO, Duration::ZERO);
        let (mut payload, mut bytes, mut pixels) = (0_u64, 0_u64, 0_u64);
        let mut rtts = [Duration::ZERO; CAPACITY];
        let mut answered = 0;
        let mut last = None;
        for record in self.records().filter(|record| record.sent_at >= since) {
            frames += 1;
            rejected += usize::from(record.rejected);
            encode += record.encode;
            encode_max = encode_max.max(record.encode);
            payload += record.payload as u64;
            bytes += record.bytes as u64;
            pixels += record.pixels;
            if let Some(rtt) = record.rtt {
                rtts[answered] = rtt;
                answered += 1;
            }
            last = Some(record);
        }
        let rtts = &mut rtts[..answered];
        rtts.sort_unstable();
        let seconds = window.as_secs_f64().max(f64::EPSILON);
        #[expect(clippy::cast_precision_loss, reason = "rates need no exact counts")]
        Summary {
            frames,
            fps: (frames - rejected) as f64 / seconds,
            encode_mean: if frames == 0 {
                Duration::ZERO
            } else {
                encode / u32::try_from(frames).unwrap_or(u32::MAX)
            },
            encode_max,
            rtt_p50: Summary::percentile(rtts, 50),
            rtt_p95: Summary::percentile(rtts, 95),
            payload_per_second: payload as f64 / seconds,
            bytes_per_second: bytes as f64 / seconds,
            pixels_per_frame: if frames == 0 {
                0.0
            } else {
                pixels as f64 / frames as f64
            },
            scale: last.map_or(1.0, |record| record.scale),
            strategy: last.map(|record| record.strategy),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_by_nearest_rank() {
        let values: Vec<Duration> = (1..=20).map(Duration::from_millis).collect();
        let percentile = Summary::percentile;
        assert_eq!(percentile(&values, 50), Some(Duration::from_millis(10)));
        assert_eq!(percentile(&values, 95), Some(Duration::from_millis(19)));
        assert_eq!(percentile(&values[..1], 95), Some(Duration::from_millis(1)));
        assert_eq!(percentile(&[], 50), None);
    }

    fn record(seq: u64, sent_at: Instant) -> FrameRecord {
        FrameRecord {
            seq,
            sent_at,
            encode: Duration::from_millis(seq % 3 + 1),
            bytes: 100,
            payload: 1000,
            pixels: 50,
            scale: 1.0,
            strategy: Strategy::Single,
            rtt: None,
            rejected: false,
        }
    }

    #[test]
    fn summaries_cover_the_window() {
        let start = Instant::now();
        let mut metrics = Metrics::new(Transport::SharedMemory);
        for seq in 1..=120 {
            let sent_at = start + Duration::from_millis(seq * 10);
            metrics.frame_received();
            metrics.record(record(seq, sent_at));
            metrics.answered(seq, Duration::from_micros(seq * 10));
        }
        let now = start + Duration::from_millis(1205);
        let summary = metrics.summary(now, Duration::from_secs(1));
        // Frames 21 to 120 fall in the last second: 100 of them.
        assert_eq!(summary.frames, 100);
        assert!((summary.fps - 100.0).abs() < 1e-9);
        assert!((summary.payload_per_second - 100_000.0).abs() < 1e-6);
        assert_eq!(summary.encode_max, Duration::from_millis(3));
        // By nearest rank: the 50th and 95th of the 100 round trips.
        assert_eq!(summary.rtt_p50, Some(Duration::from_micros(700)));
        assert_eq!(summary.rtt_p95, Some(Duration::from_micros(1150)));
        assert_eq!(summary.strategy, Some(Strategy::Single));
        assert_eq!((metrics.received(), metrics.sent()), (120, 120));
        assert_eq!(metrics.transport(), Transport::SharedMemory);
    }

    #[test]
    fn rejected_frames_are_neither_answered_nor_presented() {
        let start = Instant::now();
        let mut metrics = Metrics::new(Transport::SharedMemory);
        for seq in 1..=3 {
            metrics.record(record(seq, start));
        }
        metrics.rejected(2);
        for seq in 1..=3 {
            metrics.answered(seq, Duration::from_millis(1));
        }
        let answered: Vec<bool> = metrics
            .records()
            .map(|record| record.rtt.is_some())
            .collect();
        assert_eq!(answered, [true, false, true]);
        let summary = metrics.summary(start, Duration::from_secs(1));
        assert_eq!(summary.frames, 3);
        assert!((summary.fps - 2.0).abs() < 1e-9);
    }

    #[test]
    fn the_ring_keeps_the_newest_frames_in_order() {
        let start = Instant::now();
        let mut metrics = Metrics::new(Transport::Inline);
        for seq in 1..=(CAPACITY as u64 + 10) {
            metrics.record(record(seq, start));
        }
        let seqs: Vec<u64> = metrics.records().map(|record| record.seq).collect();
        assert_eq!(seqs.len(), CAPACITY);
        assert_eq!(seqs[0], 11);
        assert_eq!(*seqs.last().unwrap(), CAPACITY as u64 + 10);
        assert!(seqs.windows(2).all(|pair| pair[0] + 1 == pair[1]));
        let empty = Metrics::new(Transport::Inline).summary(start, Duration::from_secs(1));
        assert_eq!((empty.frames, empty.rtt_p50), (0, None));
    }
}
