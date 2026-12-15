//! Shared helpers for integration tests.

use std::time::Instant;

use tgk::{App, Exit, Step};
use tgk_protocol::model::{DecodedImage, Media, Model, Rule};

/// Reference-model [`Media`] implementation that decompresses inline zlib payloads and decodes
/// PNG data.
#[derive(Debug, Default)]
pub(crate) struct Inflating;

impl tgk_protocol::model::Media for Inflating {
    fn take_shared_memory(&mut self, _: &[u8]) -> Result<Vec<u8>, tgk_protocol::model::MediaError> {
        Err(tgk_protocol::model::MediaError::Missing)
    }

    fn read_file(&mut self, _: &[u8]) -> Result<Vec<u8>, tgk_protocol::model::MediaError> {
        Err(tgk_protocol::model::MediaError::Missing)
    }

    fn take_file(&mut self, _: &[u8]) -> Result<Vec<u8>, tgk_protocol::model::MediaError> {
        Err(tgk_protocol::model::MediaError::Missing)
    }

    fn inflate(
        &mut self,
        data: &[u8],
        limit: usize,
    ) -> Result<Vec<u8>, tgk_protocol::model::MediaError> {
        miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(data, limit)
            .map_err(|_| tgk_protocol::model::MediaError::Corrupt)
    }

    fn decode_png(&mut self, data: &[u8]) -> Result<DecodedImage, tgk_protocol::model::MediaError> {
        let picture =
            tgk::png::decode(data).map_err(|_| tgk_protocol::model::MediaError::Corrupt)?;
        Ok(DecodedImage {
            width: picture.size().width,
            height: picture.size().height,
            rgba: picture.pixels().to_vec(),
        })
    }
}

/// Runs `app` until `deadline` or session exit, returning the [`Exit`] reason if it ended.
pub(crate) fn run_until(app: &mut App, deadline: Instant) -> Option<Exit> {
    loop {
        match app.next(Some(deadline)).expect("app event loop") {
            Step::Exit(exit) => return Some(exit),
            Step::Timeout => return None,
            _ => {}
        }
    }
}

/// Finds byte offsets in `stream` where a frame becomes visible: right after each synchronized
/// update end (`ESC[?2026l`), each DA1 fence (`ESC[c`), and the end of the stream.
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

/// Asserts that `model` recorded no protocol violations other than the harmless startup delete
/// of an unused image ID.
pub(crate) fn assert_clean<M: Media>(model: &Model<M>, context: &str) {
    let violations: Vec<_> = model
        .violations()
        .iter()
        .filter(|violation| !matches!(violation.rule, Rule::UnknownImage { .. }))
        .collect();
    assert!(violations.is_empty(), "{context}: {violations:?}");
}
