//! File-backed diagnostic logging that never writes to the terminal.
//!
//! Logging is silent until [`init`] or [`init_with`] configures a destination and [`Level`].
//! Disabled log sites cost only a single relaxed atomic load and skip argument formatting.
//! Each log line contains a UTC RFC 3339 timestamp, severity level, module target, and message:
//!
//! ```text
//! 2026-12-04T19:03:12.123Z WARN  tgk::presenter: fence timed out after 2.0 s; redrawing
//! ```

use std::fmt;
use std::fs::OpenOptions;
use std::io::{self, LineWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

/// Minimum severity threshold for recorded log messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// Unrecoverable or significant failures.
    Error = 1,
    /// Recoverable issues and fallbacks (for example, an unavailable transport).
    Warn,
    /// High-level lifecycle and configuration choices (transports, strategies, dimensions).
    Info,
    /// Detailed diagnostic information.
    Debug,
    /// Verbose per-frame tracing.
    Trace,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warn => "WARN",
            Self::Info => "INFO",
            Self::Debug => "DEBUG",
            Self::Trace => "TRACE",
        }
    }
}

impl fmt::Display for Level {
    /// Formats as an uppercase level name (e.g. `"WARN"`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Active log level (`0` disables all logging).
static LEVEL: AtomicU8 = AtomicU8::new(0);

type Sink = Box<dyn Write + Send>;

static SINK: Mutex<Option<Sink>> = Mutex::new(None);

/// Opens or creates the log file at `path` in append mode and enables logging up to `level`.
///
/// # Errors
///
/// Returns an [`io::Error`] if the file cannot be opened or created.
pub fn init(path: &Path, level: Level) -> io::Result<()> {
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    init_with(LineWriter::new(file), level);
    Ok(())
}

/// Configures a custom line-oriented [`Write`] sink and enables logging up to `level`.
pub fn init_with(writer: impl Write + Send + 'static, level: Level) {
    let mut sink = SINK.lock().unwrap_or_else(PoisonError::into_inner);
    *sink = Some(Box::new(writer));
    LEVEL.store(level as u8, Ordering::Relaxed);
}

/// Disables logging, flushes any buffered output, and drops the current sink.
pub fn close() {
    LEVEL.store(0, Ordering::Relaxed);
    let mut sink = SINK.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(mut writer) = sink.take() {
        let _ = writer.flush();
    }
}

/// Returns `true` if messages at `level` will currently be logged.
#[must_use]
pub fn enabled(level: Level) -> bool {
    level as u8 <= LEVEL.load(Ordering::Relaxed)
}

/// Writes a formatted log entry if `level` is enabled.
///
/// Write failures are silently ignored so logging never disrupts the application.
pub fn write(level: Level, target: &str, message: fmt::Arguments<'_>) {
    if !enabled(level) {
        return;
    }
    let time = timestamp(SystemTime::now());
    let mut sink = SINK.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(writer) = sink.as_mut() {
        let _ = writeln!(writer, "{time} {:<5} {target}: {message}", level.name());
    }
}

// Crate-internal logging macros (`error!`, `warn!`, `info!`, `debug!`), exported to later
// modules via `#[macro_use]`. Each short-circuits before formatting when its level is disabled.

#[allow(unused_macros, reason = "invoked by the level-specific macros below")]
macro_rules! log_at {
    ($level:expr, $($arg:tt)+) => {
        if $crate::log::enabled($level) {
            $crate::log::write($level, module_path!(), format_args!($($arg)+));
        }
    };
}

#[allow(
    unused_macros,
    reason = "available crate-wide regardless of current call sites"
)]
macro_rules! error {
    ($($arg:tt)+) => { log_at!($crate::log::Level::Error, $($arg)+) };
}

#[allow(
    unused_macros,
    reason = "available crate-wide regardless of current call sites"
)]
macro_rules! warn {
    ($($arg:tt)+) => { log_at!($crate::log::Level::Warn, $($arg)+) };
}

#[allow(
    unused_macros,
    reason = "available crate-wide regardless of current call sites"
)]
macro_rules! info {
    ($($arg:tt)+) => { log_at!($crate::log::Level::Info, $($arg)+) };
}

#[allow(
    unused_macros,
    reason = "available crate-wide regardless of current call sites"
)]
macro_rules! debug {
    ($($arg:tt)+) => { log_at!($crate::log::Level::Debug, $($arg)+) };
}

fn timestamp(time: SystemTime) -> Timestamp {
    let since_epoch = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    Timestamp {
        seconds: since_epoch.as_secs(),
        millis: since_epoch.subsec_millis(),
    }
}

struct Timestamp {
    seconds: u64,
    millis: u32,
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let days = self.seconds / 86_400;
        let (year, month, day) = civil_from_days(days);
        let of_day = self.seconds % 86_400;
        write!(
            f,
            "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
            of_day / 3600,
            of_day / 60 % 60,
            of_day % 60,
            self.millis
        )
    }
}

/// Converts days since 1970-01-01 to `(year, month, day)` using Howard Hinnant's civil-date
/// algorithm.
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    // Shift epoch to 0000-03-01 so leap days fall at the end of each 400-year era.
    let days = days + 719_468;
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = era * 400 + year_of_era + u64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    #[test]
    fn timestamps_are_utc_dates() {
        let at = |seconds: u64, millis: u64| {
            timestamp(UNIX_EPOCH + Duration::from_millis(seconds * 1000 + millis)).to_string()
        };
        assert_eq!(at(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(at(951_782_400, 7), "2000-02-29T00:00:00.007Z");
        assert_eq!(at(1_796_411_592, 123), "2026-12-04T19:13:12.123Z");
        assert_eq!(at(4_107_542_399, 999), "2100-02-28T23:59:59.999Z");
        assert_eq!(at(4_107_542_400, 0), "2100-03-01T00:00:00.000Z");
    }

    /// A log in memory, shared with the test.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// The only test that touches the process's log, which the tests share.
    #[test]
    fn writes_lines_at_and_above_the_level() {
        let log = Shared::default();
        init_with(log.clone(), Level::Info);
        assert!(enabled(Level::Warn) && enabled(Level::Info) && !enabled(Level::Debug));
        warn!("shared memory not reachable; sending frames {}", "inline");
        debug!("not written: {}", unreachable_if_formatted());
        info!("strategy {}", "tiled");
        close();
        info!("after closing");
        let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(lines[0].ends_with(
            "Z WARN  tgk::log::tests: shared memory not reachable; sending frames inline"
        ));
        assert!(lines[1].ends_with("Z INFO  tgk::log::tests: strategy tiled"));
        assert_eq!(lines[0].find('T'), Some(10));
        assert!(!enabled(Level::Error));
    }

    fn unreachable_if_formatted() -> &'static str {
        panic!("a message below the level was formatted");
    }

    #[test]
    fn levels_order_by_verbosity() {
        assert!(Level::Error < Level::Warn && Level::Debug < Level::Trace);
        assert_eq!(Level::Debug.to_string(), "DEBUG");
    }
}
