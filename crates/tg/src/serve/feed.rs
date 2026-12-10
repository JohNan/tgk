//! Tails a JSONL update file for a `tg serve` chart view (similar to `tail -f`).
//!
//! Reads existing lines on startup, polls for appended lines, resets to offset 0 if the file is
//! truncated/rewritten, and logs and skips invalid lines.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tgk::json::Json;
use tgk::log::Level;

const POLL: Duration = Duration::from_millis(150);
const MAX_LINE: usize = 16 << 20;

/// Background file tailer that stops when dropped. `id` distinguishes updates from a replaced feed.
#[derive(Debug)]
pub(crate) struct Feed {
    pub(crate) id: u64,
    stop: Arc<AtomicBool>,
}

impl Feed {
    pub(crate) fn follow(
        id: u64,
        path: PathBuf,
        deliver: impl Fn(Json) -> bool + Send + 'static,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut reader = Lines::default();
            while !stopped.load(Ordering::Relaxed) {
                for update in reader.read(&path) {
                    if !deliver(update) {
                        return;
                    }
                }
                std::thread::sleep(POLL);
            }
        });
        Self { id, stop }
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[derive(Debug, Default)]
struct Lines {
    offset: u64,
    partial: Vec<u8>,
}

impl Lines {
    fn read(&mut self, path: &PathBuf) -> Vec<Json> {
        let Ok(mut file) = File::open(path) else {
            return Vec::new();
        };
        let Ok(len) = file.metadata().map(|metadata| metadata.len()) else {
            return Vec::new();
        };
        if len < self.offset {
            // File was truncated or rewritten; restart from the beginning.
            self.offset = 0;
            self.partial.clear();
        }
        if len == self.offset || file.seek(SeekFrom::Start(self.offset)).is_err() {
            return Vec::new();
        }
        let before = self.partial.len();
        let Ok(read) = file.take(len - self.offset).read_to_end(&mut self.partial) else {
            self.partial.truncate(before);
            return Vec::new();
        };
        self.offset += read as u64;
        let mut updates = Vec::new();
        let mut start = 0;
        while let Some(end) = self.partial[start..].iter().position(|&byte| byte == b'\n') {
            let line = &self.partial[start..start + end];
            start += end + 1;
            let update = match std::str::from_utf8(line) {
                Ok(line) => crate::chart::update(line),
                Err(_) => Err("skipping non-UTF-8 update".to_owned()),
            };
            match update {
                Ok(Some(update)) => updates.push(update),
                Ok(None) => {}
                Err(why) => tgk::log::write(Level::Warn, module_path!(), format_args!("{why}")),
            }
        }
        self.partial.drain(..start);
        if self.partial.len() > MAX_LINE {
            self.partial.clear();
        }
        updates
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    #[test]
    fn lines_are_read_as_they_are_written_and_again_when_the_file_starts_over() {
        let path =
            std::env::temp_dir().join(format!("tg-serve-feed-{}.ndjson", std::process::id()));
        std::fs::write(&path, "{\"a\":1}\nnot json\n{\"b\":").unwrap();
        let mut lines = Lines::default();
        assert_eq!(lines.read(&path), vec![Json::object([("a", 1_i64)])]);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"2}\n[3]\n").unwrap();
        assert_eq!(lines.read(&path), vec![Json::object([("b", 2_i64)])]);
        assert_eq!(lines.read(&path), []);
        std::fs::write(&path, "{\"c\":3}\n").unwrap();
        assert_eq!(lines.read(&path), vec![Json::object([("c", 3_i64)])]);
        let _ = std::fs::remove_file(&path);
    }
}
