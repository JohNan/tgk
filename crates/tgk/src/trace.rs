//! Chrome Trace Event JSON writer (compatible with Perfetto and `chrome://tracing`).
//!
//! Records each frame presentation as a complete (`X`) span on the engine thread and each
//! fence round-trip as an async (`b`/`e`) span.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::time::Instant;

use crate::metrics::FrameRecord;

const PID: u32 = 1;
const ENGINE: u32 = 1;

#[derive(Debug)]
pub(crate) struct Trace {
    writer: BufWriter<File>,
    start: Instant,
    /// Set once a write fails so tracing stops quietly without crashing the app.
    failed: bool,
}

impl Trace {
    pub(crate) fn create(path: &Path) -> io::Result<Self> {
        let mut writer = BufWriter::new(File::create(path)?);
        write!(
            writer,
            r#"[
{{"name":"thread_name","ph":"M","pid":{PID},"tid":{ENGINE},"args":{{"name":"engine"}}}}"#
        )?;
        Ok(Self {
            writer,
            start: Instant::now(),
            failed: false,
        })
    }

    fn micros(&self, at: Instant) -> f64 {
        at.saturating_duration_since(self.start).as_secs_f64() * 1e6
    }

    pub(crate) fn present(&mut self, surface: u32, record: &FrameRecord) {
        let ts = self.micros(record.sent_at);
        let dur = record.encode.as_secs_f64() * 1e6;
        let strategy = record.strategy.name();
        self.event(format_args!(
            r#"{{"name":"present","cat":"frame","ph":"X","ts":{ts:.1},"dur":{dur:.1},"pid":{PID},"tid":{ENGINE},"args":{{"surface":{surface},"frame":{},"bytes":{},"payload":{},"pixels":{},"scale":{},"strategy":"{strategy}"}}}}"#,
            record.seq, record.bytes, record.payload, record.pixels, record.scale
        ));
    }

    pub(crate) fn flight(
        &mut self,
        surface: u32,
        seq: u64,
        sent_at: Instant,
        answered_at: Instant,
    ) {
        let id = (u64::from(surface) << 40) | seq;
        let (begin, end) = (self.micros(sent_at), self.micros(answered_at));
        for (phase, ts) in [('b', begin), ('e', end)] {
            self.event(format_args!(
                r#"{{"name":"in flight","cat":"fence","ph":"{phase}","id":{id},"ts":{ts:.1},"pid":{PID},"tid":{ENGINE},"args":{{"surface":{surface},"frame":{seq}}}}}"#
            ));
        }
    }

    pub(crate) fn finish(mut self) -> io::Result<()> {
        self.writer.write_all(b"\n]\n")?;
        self.writer.flush()
    }

    fn event(&mut self, event: std::fmt::Arguments<'_>) {
        if self.failed {
            return;
        }
        let written = self
            .writer
            .write_all(b",\n")
            .and_then(|()| self.writer.write_fmt(event));
        if let Err(error) = written {
            warn!("failed to write trace event; disabling trace output: {error}");
            self.failed = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::presenter::Strategy;
    use tgk_core::json::Json;

    #[test]
    fn traces_are_json_arrays_of_events() {
        let path = std::env::temp_dir().join(format!("tgk-trace-{}.json", std::process::id()));
        let mut trace = Trace::create(&path).unwrap();
        let sent_at = trace.start + Duration::from_millis(5);
        let record = FrameRecord {
            seq: 3,
            sent_at,
            encode: Duration::from_micros(1500),
            bytes: 120,
            payload: 6_400_000,
            pixels: 1_600_000,
            scale: 0.5,
            strategy: Strategy::Tiled,
            rtt: None,
            rejected: false,
        };
        trace.present(1, &record);
        trace.flight(1, 3, sent_at, sent_at + Duration::from_micros(700));
        trace.finish().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(text.starts_with("[\n{\"name\":\"thread_name\""), "{text}");
        assert!(text.ends_with("}\n]\n"), "{text}");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 6, "{text}");
        assert_eq!(
            lines[2],
            r#"{"name":"present","cat":"frame","ph":"X","ts":5000.0,"dur":1500.0,"pid":1,"tid":1,"args":{"surface":1,"frame":3,"bytes":120,"payload":6400000,"pixels":1600000,"scale":0.5,"strategy":"tiled"}},"#
        );
        assert!(lines[3].contains(r#""ph":"b","id":1099511627779,"ts":5000.0"#));
        assert!(lines[4].contains(r#""ph":"e","id":1099511627779,"ts":5700.0"#));
        // The trace's own JSON writer agrees on how numbers look.
        assert_eq!(Json::from(0.5_f64).to_string(), "0.5");
    }
}
