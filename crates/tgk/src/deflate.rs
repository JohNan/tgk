//! Parallel deflate compression: data is compressed independently in [parts](Part) and then
//! [joined](join) into a single zlib stream.

use miniz_oxide::deflate::core::{
    CompressorOxide, TDEFLFlush, TDEFLStatus, compress, create_comp_flags_from_zip_params,
};
use miniz_oxide::{MZ_ADLER32_INIT, mz_adler32_oxide};

/// Zlib stream header: 32 KiB window, fastest compression hint.
const HEADER: [u8; 2] = [0x78, 0x01];

/// Empty raw deflate block (final block with zero bytes).
const NOTHING: [u8; 2] = [0x03, 0x00];

/// One thread's reusable deflate compressor and output buffer.
pub(crate) struct Part {
    compressor: Box<CompressorOxide>,
    /// Compressed bytes occupy `..self.written`.
    out: Vec<u8>,
    written: usize,
    /// Adler-32 checksum and uncompressed length of the last compressed chunk.
    adler: u32,
    len: usize,
}

impl Part {
    pub(crate) fn new() -> Self {
        // Raw deflate (no zlib header or checksum); the level is set per call.
        let flags = create_comp_flags_from_zip_params(1, -15, 0);
        Self {
            compressor: Box::new(CompressorOxide::new(flags)),
            out: Vec::new(),
            written: 0,
            adler: MZ_ADLER32_INIT,
            len: 0,
        }
    }

    /// Pre-allocates output capacity for `len` input bytes so later compression does not allocate.
    pub(crate) fn reserve(&mut self, len: usize) {
        self.out
            .reserve(room_for(len).saturating_sub(self.out.len()));
    }

    /// Compresses `data` at zlib level `level`.
    ///
    /// The `last` part finishes the deflate stream; earlier parts sync-flush to a byte boundary so
    /// the next part can be concatenated directly.
    pub(crate) fn compress(&mut self, data: &[u8], level: u8, last: bool) {
        let room = room_for(data.len());
        if self.out.len() < room {
            self.out.resize(room, 0);
        }
        let (flush, end) = if last {
            (TDEFLFlush::Finish, TDEFLStatus::Done)
        } else {
            (TDEFLFlush::Sync, TDEFLStatus::Okay)
        };
        self.compressor.reset();
        self.compressor.set_compression_level_raw(level);
        let (status, consumed, written) =
            compress(&mut self.compressor, data, &mut self.out, flush);
        debug_assert!(
            status == end && consumed == data.len() && written < self.out.len(),
            "the output always has room"
        );
        self.written = written;
        self.adler = mz_adler32_oxide(MZ_ADLER32_INIT, data);
        self.len = data.len();
    }

    /// Compressed bytes from the last [`compress`](Self::compress) call.
    pub(crate) fn data(&self) -> &[u8] {
        &self.out[..self.written]
    }
}

/// Worst-case compressed buffer size for `len` bytes, including stored-block overhead.
pub(crate) fn room_for(len: usize) -> usize {
    len + len / 64 + 64
}

/// Appends a complete zlib stream assembled from `parts` to `out`.
pub(crate) fn join<'a>(parts: impl Iterator<Item = &'a Part>, out: &mut Vec<u8>) {
    out.extend_from_slice(&HEADER);
    let mut adler = MZ_ADLER32_INIT;
    let mut empty = true;
    for part in parts {
        out.extend_from_slice(part.data());
        adler = adler32_combine(adler, part.adler, part.len);
        empty = false;
    }
    if empty {
        out.extend_from_slice(&NOTHING);
    }
    out.extend_from_slice(&adler.to_be_bytes());
}

/// Combines the Adler-32 checksums of two consecutive buffers (where the second is `len` bytes
/// long) into the checksum of their concatenation, matching zlib's `adler32_combine`.
fn adler32_combine(first: u32, second: u32, len: usize) -> u32 {
    const BASE: u64 = 65_521;
    let remainder = (len as u64) % BASE;
    let (first_low, first_high) = (u64::from(first & 0xffff), u64::from(first >> 16));
    let (second_low, second_high) = (u64::from(second & 0xffff), u64::from(second >> 16));
    let low = (first_low + second_low + BASE - 1) % BASE;
    let high = (remainder * first_low + first_high + second_high + BASE - remainder) % BASE;
    u32::try_from(high << 16 | low).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use miniz_oxide::inflate::decompress_to_vec_zlib;

    use super::*;
    use crate::test_rng::Rng;

    #[test]
    fn parts_join_into_one_stream() {
        let mut rng = Rng::new(0xdef1_a7e0);
        // Random noise (incompressible) followed by zeros (compresses to nearly nothing).
        let mut data = vec![0; 300_000];
        rng.fill(&mut data[..120_000]);
        let mut parts = [Part::new(), Part::new(), Part::new()];
        for level in [1, 2, 4, 6] {
            for cuts in [vec![0, 300_000], vec![0, 1, 70_001, 300_000]] {
                let count = cuts.len() - 1;
                for (index, part) in parts[..count].iter_mut().enumerate() {
                    let piece = &data[cuts[index]..cuts[index + 1]];
                    part.reserve(piece.len());
                    part.compress(piece, level, index + 1 == count);
                }
                let mut stream = Vec::new();
                join(parts[..count].iter(), &mut stream);
                assert!(
                    (120_000..125_000).contains(&stream.len()),
                    "{}",
                    stream.len()
                );
                assert!(decompress_to_vec_zlib(&stream).unwrap() == data, "{cuts:?}");
            }
        }
        let mut nothing = Vec::new();
        join(std::iter::empty(), &mut nothing);
        assert_eq!(decompress_to_vec_zlib(&nothing).unwrap(), []);
    }

    #[test]
    fn checksums_combine_as_one_over_the_whole() {
        let mut data = vec![0; 200_000];
        Rng::new(0xad1e).fill(&mut data);
        let whole = mz_adler32_oxide(MZ_ADLER32_INIT, &data);
        for cut in [0, 1, 5551, 65_521, 100_000, 199_999, 200_000] {
            let (first, second) = data.split_at(cut);
            let parts = [first, second].map(|part| mz_adler32_oxide(MZ_ADLER32_INIT, part));
            let combined = adler32_combine(parts[0], parts[1], second.len());
            assert_eq!(combined, whole, "cut at {cut}");
        }
    }
}
