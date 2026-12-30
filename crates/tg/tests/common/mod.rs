//! Shared test helpers for `tg` integration tests.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use tgk_protocol::model::{DecodedImage, Media, MediaError};
use tgk_term::harness::{Harness, Profile, Session, isolate};

/// Media loader for the reference model that inflates inline zlib data and decodes PNG images.
#[allow(dead_code, reason = "not every test file rasterizes terminal output")]
#[derive(Debug, Default)]
pub(crate) struct Inflating;

impl Media for Inflating {
    fn take_shared_memory(&mut self, _: &[u8]) -> Result<Vec<u8>, MediaError> {
        Err(MediaError::Missing)
    }

    fn read_file(&mut self, _: &[u8]) -> Result<Vec<u8>, MediaError> {
        Err(MediaError::Missing)
    }

    fn take_file(&mut self, _: &[u8]) -> Result<Vec<u8>, MediaError> {
        Err(MediaError::Missing)
    }

    fn inflate(&mut self, data: &[u8], limit: usize) -> Result<Vec<u8>, MediaError> {
        miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(data, limit)
            .map_err(|_| MediaError::Corrupt)
    }

    fn decode_png(&mut self, data: &[u8]) -> Result<DecodedImage, MediaError> {
        let picture = tgk::png::decode(data).map_err(|_| MediaError::Corrupt)?;
        Ok(DecodedImage {
            width: picture.size().width,
            height: picture.size().height,
            rgba: picture.pixels().to_vec(),
        })
    }
}

/// Byte offsets in `stream` where a frame boundary occurs (synchronized update end, DA1 fence,
/// and end of stream).
#[allow(dead_code, reason = "not every test file rasterizes terminal output")]
pub(crate) fn checkpoints(stream: &[u8]) -> Vec<usize> {
    let mut offsets: Vec<usize> = [&b"\x1b[?2026l"[..], b"\x1b[c"]
        .into_iter()
        .flat_map(|end| {
            stream
                .windows(end.len())
                .enumerate()
                .filter(move |(_, bytes)| *bytes == end)
                .map(move |(at, _)| at + end.len())
        })
        .chain([stream.len()])
        .collect();
    offsets.sort_unstable();
    offsets.dedup();
    offsets
}

/// Runtime key hints appended to the status row on this platform.
#[allow(dead_code, reason = "not every test file reads a status row")]
pub(crate) const RUNTIME_KEYS: &str = if cfg!(target_os = "macos") {
    " | F12 HUD | ⌃Q quit"
} else {
    " | F12 HUD | Ctrl+Q quit"
};

/// Builds a `tg` command isolated from the host environment (using [`isolate`]).
#[allow(dead_code, reason = "not every test file runs tg itself")]
pub(crate) fn tg_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tg"));
    isolate(&mut command);
    command.env("TGK_LADYBIRD_HOST", host());
    command
}

/// Returns `TGK_LADYBIRD_HOST`, or [`NO_HOST`] when unset or empty so child `tg` processes never
/// pick up an installed `tg`.
///
/// Does not check that the path exists, because some tests point at a missing host on purpose.
pub(crate) fn host() -> PathBuf {
    std::env::var_os("TGK_LADYBIRD_HOST")
        .filter(|host| !host.is_empty())
        .map_or_else(|| NO_HOST.into(), PathBuf::from)
}

/// Returns `true` if `TGK_LADYBIRD_HOST` is set, skipping if unset or empty and panicking if it
/// points to a missing file.
#[allow(dead_code, reason = "not every test file renders")]
pub(crate) fn host_found() -> bool {
    let host = host();
    if host == Path::new(NO_HOST) {
        eprintln!("skipped: TGK_LADYBIRD_HOST is not set");
        return false;
    }
    tgk::ladybird::locate(Some(&host)).expect("a Ladybird host");
    true
}

/// Non-existent Ladybird host path used to test missing-host behavior.
#[allow(dead_code, reason = "not every test file runs tg without a host")]
pub(crate) const NO_HOST: &str = "/nonexistent/tgk-ladybird-host";

/// Creates a PTY harness for `profile` with `TGK_LADYBIRD_HOST` set from [`host`].
#[allow(dead_code, reason = "not every test file uses the harness")]
pub(crate) fn harness(profile: Profile) -> Harness {
    Harness::new(profile).env("TGK_LADYBIRD_HOST", host())
}

/// Sends Ctrl+Q (Kitty keyboard encoding) and verifies `tg` exits cleanly and restores the screen.
#[allow(dead_code, reason = "inline tests exit without Ctrl+Q")]
pub(crate) fn quit(session: Session, timeout: Duration) {
    session.send(b"\x1b[113;5u").expect("Ctrl-Q");
    let outcome = session.wait(timeout).expect("tg ends");
    let output = String::from_utf8_lossy(&outcome.output);
    assert!(outcome.status.success(), "{output:?}");
    assert!(
        output.ends_with("\x1b[?1049l\x1b[5n"),
        "the screen restored: {output:?}"
    );
}
