//! Single-line performance HUD rendered into the status row.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use crate::metrics::Summary;
use crate::presenter::Strategy;
use crate::transport::Transport;

pub(crate) const REFRESH: Duration = Duration::from_millis(250);
pub(crate) const WINDOW: Duration = Duration::from_secs(1);

#[derive(Debug, Default)]
pub(crate) struct Hud {
    next_draw: Option<Instant>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Status {
    pub(crate) in_flight: usize,
    pub(crate) credits: usize,
    pub(crate) transport: Transport,
}

impl Hud {
    pub(crate) fn is_shown(&self) -> bool {
        self.next_draw.is_some()
    }

    pub(crate) fn set_shown(&mut self, shown: bool, now: Instant) {
        self.next_draw = shown.then_some(now);
    }

    pub(crate) fn next_draw(&self) -> Option<Instant> {
        self.next_draw
    }

    /// Formats the HUD status line and schedules the next refresh.
    pub(crate) fn line(&mut self, summary: &Summary, status: Status, now: Instant) -> String {
        self.next_draw = Some(now + REFRESH);
        let mut text = String::new();
        let _ = write!(
            text,
            " {:.0} fps | {:.1} ms | rtt {} | {}/{} in flight | scale {:.2} | {} | {} | {:.0} MB/s",
            summary.fps,
            summary.encode_mean.as_secs_f64() * 1000.0,
            Millis(summary.rtt_p50, summary.rtt_p95),
            status.in_flight,
            status.credits,
            summary.scale,
            summary.strategy.map_or("-", Strategy::name),
            status.transport,
            summary.payload_per_second / 1e6,
        );
        text
    }
}

/// Formats p50/p95 round-trip latency as `"0.6/0.9 ms"`, or `"-"` when unavailable.
struct Millis(Option<Duration>, Option<Duration>);

impl std::fmt::Display for Millis {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.0, self.1) {
            (Some(median), Some(high)) => write!(
                f,
                "{:.1}/{:.1} ms",
                median.as_secs_f64() * 1000.0,
                high.as_secs_f64() * 1000.0
            ),
            _ => f.write_str("-"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::Metrics;

    #[test]
    fn makes_the_line_and_comes_due_again() {
        let now = Instant::now();
        let mut hud = Hud::default();
        let summary = Metrics::new(Transport::SharedMemory).summary(now, WINDOW);
        let status = Status {
            in_flight: 1,
            credits: 2,
            transport: Transport::SharedMemory,
        };
        assert!(!hud.is_shown());
        assert_eq!(hud.next_draw(), None);
        hud.set_shown(true, now);
        assert!(hud.is_shown());
        assert_eq!(hud.next_draw(), Some(now), "drawn at once");
        let line = hud.line(&summary, status, now);
        assert!(line.starts_with(" 0 fps | 0.0 ms | rtt - | 1/2 in flight"));
        assert!(line.ends_with("| shared memory | 0 MB/s"));
        assert_eq!(hud.next_draw(), Some(now + REFRESH));
        hud.set_shown(false, now);
        assert_eq!(hud.next_draw(), None);
    }
}
