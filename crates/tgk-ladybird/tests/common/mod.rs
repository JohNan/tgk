//! Shared helpers for Ladybird host integration tests.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use tgk_core::{EventSink, RendererEvent};
use tgk_ladybird::{LadybirdError, LadybirdOptions, locate};

pub(crate) fn scratch(name: &str) -> PathBuf {
    let directory =
        std::env::temp_dir().join(format!("tgk-ladybird-host-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("failed to create scratch directory");
    directory
}

pub(crate) fn options(host: &Path) -> LadybirdOptions {
    LadybirdOptions::new().host(Some(host.to_owned()))
}

pub(crate) fn sink() -> (EventSink, Receiver<RendererEvent>) {
    EventSink::channel(4096)
}

/// Polls `events` up to `timeout` until `wanted` returns `Some(T)`.
pub(crate) fn expect<T>(
    events: &Receiver<RendererEvent>,
    timeout: Duration,
    mut wanted: impl FnMut(RendererEvent) -> Option<T>,
) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(left) {
            Ok(event) => {
                if let Some(found) = wanted(event) {
                    return found;
                }
            }
            Err(error) => panic!("expected event did not arrive within {timeout:?}: {error}"),
        }
    }
}

/// Returns the configured real host binary, or `None` to skip the test when none is installed.
///
/// Panics if `TGK_LADYBIRD_HOST` is set to a missing or broken path.
pub(crate) fn real_host() -> Option<PathBuf> {
    match locate(None) {
        Ok(location) => Some(location.path),
        Err(error @ LadybirdError::NotFound) => {
            eprintln!("skipped: no Ladybird host ({error})");
            None
        }
        Err(error) => panic!("Ladybird host: {error}"),
    }
}

pub(crate) fn page(directory: &Path, html: &str) -> String {
    let path = directory.join("page.html");
    std::fs::write(&path, html).expect("failed to write test page");
    format!("file://{}", path.display())
}
