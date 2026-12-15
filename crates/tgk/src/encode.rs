//! Compact PNG encoding for pixels traveling over a link.
//!
//! [`Encoder`] chooses the encoding that fits each image best:
//!
//! - **Palette**: one byte per pixel, lossless for up to 256 colors. Under [`Fidelity::Near`],
//!   images with more colors are quantized to 256, keeping them sharp at a fraction of the size.
//! - **Truecolor**: 3 or 4 bytes per pixel, using whichever PNG scanline filter compresses a
//!   sample of each band best. Smooth gradients often take fewer bytes this way than with a
//!   palette.
//!
//! Large images are encoded in horizontal bands across multiple threads and joined into a single
//! zlib stream, reusing working buffers across frames.

use std::ops::Range;
use std::sync::atomic::AtomicBool;

use tgk_core::{PixelSize, parallel};

use crate::deflate::{self, Part, room_for};
use crate::palette::{ENTRIES, MAX_COLORS, Palette, Tally};

/// Minimum pixels per worker thread when encoding (about 1 ms of work).
const BAND_PIXELS: u64 = 1 << 17;

/// Below this pixel count, try both palette and truecolor encoding when the palette header might
/// outweigh what indexed scanlines save.
const SMALL_PIXELS: usize = 1 << 14;

/// Rows sampled per band for filter selection, or across all bands to decide whether truecolor
/// beats a palette.
const SAMPLE_ROWS: usize = 12;

/// PNG scanline filters tried for truecolor rows besides None (0): Sub, Up, and Paeth.
const FILTERS: [u8; 3] = [1, 2, 4];

/// Maximum percentage of the unfiltered sample size a PNG filter must stay under to be chosen.
///
/// The bar is high because each sample is only a few rows tall: repetition over longer distances
/// does not show up in it, and unfiltered rows compress that repetition better.
const FILTER_GAIN: usize = 85;

/// Straight-alpha RGBA pixels to encode: `size.height` rows starting at `pixels`, separated by
/// `stride` bytes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Source<'a> {
    pub(crate) pixels: &'a [u8],
    pub(crate) stride: usize,
    pub(crate) size: PixelSize,
    /// True when every pixel is opaque.
    pub(crate) opaque: bool,
    pub(crate) enlarged: Option<Enlarged>,
}

/// Repeats each [`Source`] pixel as a square block so a lower-resolution image can fill a
/// full-resolution slot.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Enlarged {
    /// Width and height of each pixel block.
    pub(crate) side: u32,
    /// Output dimensions; blocks along the right and bottom edges are clipped to fit.
    pub(crate) size: PixelSize,
}

impl<'a> Source<'a> {
    fn width(&self) -> usize {
        self.size.width as usize
    }

    /// Output dimensions of the encoded image.
    pub(crate) fn shown(&self) -> PixelSize {
        self.enlarged.map_or(self.size, |enlarged| enlarged.size)
    }

    /// Copies the output RGBA pixels (expanding [`Enlarged`] blocks if set) tightly packed into
    /// `out`.
    pub(crate) fn copy_to(&self, out: &mut [u8]) {
        let side = self.enlarged.map_or(1, |enlarged| enlarged.side as usize);
        let rows = out.chunks_exact_mut(self.shown().width as usize * 4);
        for (y, out) in rows.enumerate() {
            let row = self.pixels[y / side * self.stride..].as_chunks::<4>().0;
            for (x, out) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                *out = row[x / side];
            }
        }
    }

    /// Yields the pixel bytes for each row in `rows`.
    fn rows(
        &self,
        rows: Range<usize>,
    ) -> impl ExactSizeIterator<Item = &'a [u8]> + Clone + use<'a> {
        let (pixels, stride, len) = (self.pixels, self.stride, self.width() * 4);
        rows.map(move |row| &pixels[row * stride..][..len])
    }
}

/// How closely encoded pixels match their source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fidelity {
    /// Lossless: every pixel is preserved exactly.
    Exact,
    /// Reduces images with more than 256 colors to a 256-color palette. Common colors stay exact
    /// and the rest shift by a few levels, which is barely noticeable outside photos.
    Near,
}

/// Compression effort preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Effort {
    /// For live frames: roughly a third smaller than the fastest level for little extra CPU time.
    Balanced,
    /// For saved images and one-off transfers.
    Thorough,
}

impl Effort {
    /// Corresponding zlib compression level.
    const fn level(self) -> u8 {
        match self {
            Self::Balanced => 4,
            Self::Thorough => 6,
        }
    }
}

/// Zlib level used for filter and truecolor-vs-palette trial samples.
const TRIAL_LEVEL: u8 = 1;

/// Reusable PNG encoder holding per-band scratch buffers.
pub(crate) struct Encoder {
    bands: Vec<Band>,
    palette: Palette,
    /// Scratch output buffer for trying the alternate encoding on small images.
    other: Vec<u8>,
}

/// Per-thread scratch buffers and trial results for one horizontal band.
struct Band {
    tally: Tally,
    /// Local color ID for each pixel in this band.
    ids: Vec<u16>,
    /// Filtered scanlines (each prefixed with its 1-byte PNG filter type).
    lines: Vec<u8>,
    part: Part,
    /// Chosen PNG filter type for truecolor rows.
    filter: u8,
    /// Compressed sample sizes as `(truecolor, palette)` bytes.
    trials: (usize, usize),
    /// Scratch scanlines for filter and palette-vs-truecolor trials.
    sample: Vec<u8>,
}

/// PNG color mode for an encoded image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Colors {
    Rgb,
    Rgba,
    Palette,
}

impl Colors {
    /// PNG `IHDR` color type byte.
    fn code(self) -> u8 {
        match self {
            Self::Rgb => 2,
            Self::Palette => 3,
            Self::Rgba => 6,
        }
    }
}

impl std::fmt::Debug for Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Encoder")
            .field("bands", &self.bands.len())
            .finish_non_exhaustive()
    }
}

impl Encoder {
    pub(crate) fn new() -> Self {
        Self {
            bands: Vec::new(),
            palette: Palette::new(),
            other: Vec::new(),
        }
    }

    /// Pre-allocates buffers for images up to `size` so encoding them later does not allocate.
    ///
    /// `most_side` is the largest width and height, in pixels, of the square blocks in an
    /// [`Enlarged`] image.
    pub(crate) fn reserve(&mut self, size: PixelSize, most_side: u32) {
        let count = |pixels: u64| usize::try_from(pixels).unwrap_or(usize::MAX);
        let area = size.area();
        let bands = parallel::share(area, BAND_PIXELS);
        while self.bands.len() < bands {
            self.bands.push(Band::new());
        }
        // An image just under the two-thread threshold gives the first band the largest workload.
        let share = (area / bands as u64).max(area.min(BAND_PIXELS * 2));
        // Work is split into bands of whole rows (or whole rows of square blocks when enlarging),
        // so a band can be slightly larger than its equal share.
        let uneven = u64::from(size.width) * u64::from(most_side) * 2;
        for band in &mut self.bands {
            band.reserve(count(share + uneven), size);
        }
        self.palette.start(bands);
        reserve_total(&mut self.other, room_for_png(SMALL_PIXELS));
    }

    /// Encodes `source` into `png`, replacing its previous contents.
    ///
    /// Returns `true` if the PNG decodes to the exact source pixels (always `false` when
    /// [`Enlarged`] is set).
    ///
    /// # Panics
    ///
    /// Panics if `source` is empty or `source.pixels` is too short for `source.size`.
    pub(crate) fn encode(
        &mut self,
        source: Source<'_>,
        fidelity: Fidelity,
        effort: Effort,
        png: &mut Vec<u8>,
    ) -> bool {
        assert!(!source.size.is_empty(), "cannot encode an empty picture");
        let height = source.size.height as usize;
        let bands = parallel::share(source.shown().area(), BAND_PIXELS).min(height);
        while self.bands.len() < bands {
            self.bands.push(Band::new());
        }
        let indexed = self.index(source, bands, fidelity);
        if source.enlarged.is_some() {
            let colors = if indexed {
                Colors::Palette
            } else {
                truecolor(source)
            };
            self.write(source, bands, colors, effort, png);
            return false;
        }
        let exact = self.palette.is_exact();
        let pixels = source.width() * height;
        let small = pixels <= SMALL_PIXELS && self.palette.colors().len() * 64 > pixels;
        if !indexed || !exact && !small && self.favors_truecolor(source, bands) {
            self.try_filters(source, bands);
            self.write(source, bands, truecolor(source), effort, png);
            return true;
        }
        self.write(source, bands, Colors::Palette, effort, png);
        // When a small image has many colors, the PLTE chunk can outweigh indexed scanline savings.
        if small {
            let mut other = std::mem::take(&mut self.other);
            self.try_filters(source, bands);
            self.write(source, bands, truecolor(source), effort, &mut other);
            let smaller = other.len() <= png.len();
            if smaller {
                // Copy instead of swapping: swapping would leave `png` with `other`'s smaller
                // capacity, forcing it to grow again for the next large picture.
                png.clear();
                png.extend_from_slice(&other);
            }
            self.other = other;
            return exact || smaller;
        }
        exact
    }

    /// Picks the best PNG scanline filter for each band's truecolor rows.
    fn try_filters(&mut self, source: Source<'_>, bands: usize) {
        let parts = &mut self.bands[..bands];
        parallel::run_at_once(shares(source, parts), |(rows, band)| {
            band.try_filters(source, sample_of(&rows, SAMPLE_ROWS));
        });
    }

    /// Returns `true` if a sample of the image compresses smaller as exact truecolor than as a
    /// palette.
    fn favors_truecolor(&mut self, source: Source<'_>, bands: usize) -> bool {
        let palette = &self.palette;
        let parts = &mut self.bands[..bands];
        let sampled = (SAMPLE_ROWS / bands).max(2);
        parallel::run_at_once(
            shares(source, parts).enumerate(),
            |(index, (rows, band))| {
                let sample = sample_of(&rows, sampled);
                band.try_filters(source, sample.clone());
                let sample = sample.start - rows.start..sample.end - rows.start;
                band.try_indices(source.width(), sample, palette.table(index));
            },
        );
        let sizes = self.bands[..bands].iter().map(|band| band.trials);
        let (truecolor, indices) =
            sizes.fold((0, 0), |sums, size| (sums.0 + size.0, sums.1 + size.1));
        truecolor < indices
    }

    /// Tallies the colors of `source` and builds a palette, returning `false` if `fidelity` does
    /// not allow it.
    fn index(&mut self, source: Source<'_>, bands: usize, fidelity: Fidelity) -> bool {
        let near = fidelity == Fidelity::Near;
        let parts = &mut self.bands[..bands];
        let most = if near { MAX_COLORS } else { ENTRIES };
        let overflow = AtomicBool::new(false);
        parallel::run_at_once(shares(source, parts), |(rows, band)| {
            band.ids.resize(rows.len() * source.width(), 0);
            let rows = source.rows(rows);
            band.tally.number(rows, &mut band.ids, most, &overflow);
        });
        let tallies = || self.bands[..bands].iter().map(|band| &band.tally);
        if !overflow.into_inner() && self.palette.fit(tallies(), near) {
            return true;
        }
        // RGB color bins do not store alpha.
        if !near || !source.opaque {
            return false;
        }
        let parts = &mut self.bands[..bands];
        parallel::run_at_once(shares(source, parts), |(rows, band)| {
            band.tally.bin(source.rows(rows), &mut band.ids);
        });
        self.palette
            .fit_bins(self.bands[..bands].iter().map(|band| &band.tally));
        true
    }

    /// Encodes `source` into `png` using `colors`, reusing the palette and band color IDs when
    /// paletted.
    fn write(
        &mut self,
        source: Source<'_>,
        bands: usize,
        colors: Colors,
        effort: Effort,
        png: &mut Vec<u8>,
    ) {
        let palette = &self.palette;
        let parts = &mut self.bands[..bands];
        parallel::run_at_once(
            shares(source, parts).enumerate(),
            |(index, (rows, band))| {
                band.lines.clear();
                match (colors, source.enlarged) {
                    (Colors::Palette, None) => {
                        band.index_lines(source.width(), palette.table(index));
                    }
                    (Colors::Palette, Some(enlarged)) => {
                        let table = palette.table(index);
                        enlarge_indices(&band.ids, source, rows, table, enlarged, &mut band.lines);
                    }
                    (Colors::Rgb, None) => band.filter_lines::<3>(source, rows),
                    (Colors::Rgba, None) => band.filter_lines::<4>(source, rows),
                    (Colors::Rgb, Some(enlarged)) => {
                        enlarge_rows::<3>(source, rows, enlarged, &mut band.lines);
                    }
                    (Colors::Rgba, Some(enlarged)) => {
                        enlarge_rows::<4>(source, rows, enlarged, &mut band.lines);
                    }
                }
                let last = index + 1 == bands;
                band.part.compress(&band.lines, effort.level(), last);
            },
        );
        png.clear();
        write_header(png, source.shown(), colors);
        if colors == Colors::Palette {
            let colors = self.palette.colors();
            chunk(png, *b"PLTE", colors.iter().map(|color| &color[..3]));
            if colors.iter().any(|color| color[3] != u8::MAX) {
                chunk(png, *b"tRNS", colors.iter().map(|color| &color[3..]));
            }
        }
        write_data(png, self.bands[..bands].iter().map(|band| &band.part));
    }
}

/// Appends the PNG signature and `IHDR` chunk to `png`.
pub(crate) fn write_header(png: &mut Vec<u8>, size: PixelSize, colors: Colors) {
    png.extend_from_slice(&crate::image::SIGNATURE);
    let header: [&[u8]; 3] = [
        &size.width.to_be_bytes(),
        &size.height.to_be_bytes(),
        // 8-bit depth, deflate compression, standard filtering, non-interlaced.
        &[8, colors.code(), 0, 0, 0],
    ];
    chunk(png, *b"IHDR", header);
}

/// Appends the `IDAT` (joined from `parts`) and `IEND` chunks to `png`.
pub(crate) fn write_data<'a>(png: &mut Vec<u8>, parts: impl Iterator<Item = &'a Part>) {
    let start = begin_chunk(png, *b"IDAT");
    deflate::join(parts, png);
    end_chunk(png, start);
    chunk(png, *b"IEND", []);
}

fn truecolor(source: Source<'_>) -> Colors {
    if source.opaque {
        Colors::Rgb
    } else {
        Colors::Rgba
    }
}

/// Splits `source`'s row range evenly across `bands`.
fn shares<'a>(
    source: Source<'_>,
    bands: &'a mut [Band],
) -> impl Iterator<Item = (Range<usize>, &'a mut Band)> + use<'a> {
    let rows = parallel::split(source.size.height as usize, bands.len());
    rows.zip(bands)
}

impl Band {
    fn new() -> Self {
        Self {
            tally: Tally::new(),
            ids: Vec::new(),
            lines: Vec::new(),
            part: Part::new(),
            filter: 0,
            trials: (0, 0),
            sample: Vec::new(),
        }
    }

    /// Pre-allocates buffers for up to `pixels` pixels from an image of `size`.
    fn reserve(&mut self, pixels: usize, size: PixelSize) {
        let lines = pixels * 4 + size.height as usize;

        reserve_total(&mut self.ids, pixels);
        reserve_total(&mut self.lines, lines);
        reserve_total(
            &mut self.sample,
            SAMPLE_ROWS * (size.width as usize * 4 + 1),
        );
        self.part.reserve(lines);
    }

    /// Writes unfiltered scanlines of palette indices from `self.ids`.
    fn index_lines(&mut self, width: usize, table: &[u8]) {
        index_rows(&self.ids, width, table, &mut self.lines);
    }

    /// Writes `N`-byte-per-pixel truecolor scanlines for `rows` using `self.filter`.
    fn filter_lines<const N: usize>(&mut self, source: Source<'_>, rows: Range<usize>) {
        filter_rows::<N>(source, rows, self.filter, &mut self.lines);
    }

    /// Picks the PNG filter that compresses `sample` best as truecolor.
    fn try_filters(&mut self, source: Source<'_>, sample: Range<usize>) {
        let mut size_with = |filter: u8| {
            self.sample.clear();
            if source.opaque {
                filter_rows::<3>(source, sample.clone(), filter, &mut self.sample);
            } else {
                filter_rows::<4>(source, sample.clone(), filter, &mut self.sample);
            }
            self.compressed_sample()
        };
        let plain = size_with(0);
        let filtered = FILTERS.map(|filter| (size_with(filter), filter));
        let best = filtered.into_iter().min().unwrap_or((plain, 0));
        let gains = best.0 * 100 < plain * FILTER_GAIN;
        (self.trials.0, self.filter) = if gains { best } else { (plain, 0) };
    }

    /// Measures the compressed size of `sample` encoded as palette indices.
    fn try_indices(&mut self, width: usize, sample: Range<usize>, table: &[u8]) {
        let ids = &self.ids[sample.start * width..sample.end * width];
        self.sample.clear();
        index_rows(ids, width, table, &mut self.sample);
        self.trials.1 = self.compressed_sample();
    }

    fn compressed_sample(&mut self) -> usize {
        self.part.compress(&self.sample, TRIAL_LEVEL, true);
        self.part.data().len()
    }
}

/// Returns up to `count` rows centered in `rows` as a representative sample.
fn sample_of(rows: &Range<usize>, count: usize) -> Range<usize> {
    let start = rows.start + rows.len().saturating_sub(count) / 2;
    start..rows.end.min(start + count)
}

/// Worst-case PNG byte length for `pixels` pixels, even if incompressible.
pub(crate) fn room_for_png(pixels: usize) -> usize {
    /// Overhead for headers, a full palette, and chunk framing.
    const REST: usize = 2048;
    // Up to 4 bytes per pixel plus up to 1 filter byte per pixel (when width is 1).
    room_for(pixels * 5) + REST
}

/// Ensures `buffer` has total capacity for at least `len` items.
pub(crate) fn reserve_total<T>(buffer: &mut Vec<T>, len: usize) {
    buffer.reserve(len.saturating_sub(buffer.len()));
}

/// Appends unfiltered palette-index scanlines for `ids` to `out`.
///
/// Filter type 0 (None) is used because numerically adjacent palette indices are not visually
/// related.
fn index_rows(ids: &[u16], width: usize, table: &[u8], out: &mut Vec<u8>) {
    for ids in ids.chunks_exact(width) {
        out.push(0);
        out.extend(ids.iter().map(|&id| table[usize::from(id)]));
    }
}

/// Appends `rows` of `source` to `out` as scanlines of the first `N` bytes per pixel using PNG
/// filter type `filter`.
fn filter_rows<const N: usize>(
    source: Source<'_>,
    rows: Range<usize>,
    filter: u8,
    out: &mut Vec<u8>,
) {
    let len = source.width() * N;
    out.reserve(rows.len() * (len + 1));
    // Above row 0 is treated as all zeros, matching no vertical prediction.
    let above = rows
        .clone()
        .map(|row| row.checked_sub(1).map(|above| above..above + 1))
        .map(|above| above.and_then(|above| source.rows(above).next()));
    for (row, above) in source.rows(rows).zip(above) {
        out.push(filter);
        let start = out.len();
        out.resize(start + len, 0);
        let line = out[start..].as_chunks_mut::<N>().0;
        let pixels = row.as_chunks::<4>().0;
        let above = above.map(|above| above.as_chunks::<4>().0);
        match (filter, above) {
            // With no row above, Paeth simplifies to Sub (left neighbor).
            (1, _) | (4, None) => {
                let left = std::iter::once(&[0; 4]).chain(pixels);
                for ((out, pixel), left) in line.iter_mut().zip(pixels).zip(left) {
                    *out = std::array::from_fn(|byte| pixel[byte].wrapping_sub(left[byte]));
                }
            }
            (2, Some(above)) => {
                for ((out, pixel), above) in line.iter_mut().zip(pixels).zip(above) {
                    *out = std::array::from_fn(|byte| pixel[byte].wrapping_sub(above[byte]));
                }
            }
            (4, Some(above)) => {
                let (mut left, mut corner) = ([0; 4], [0; 4]);
                for ((out, pixel), above) in line.iter_mut().zip(pixels).zip(above) {
                    *out = std::array::from_fn(|byte| {
                        let predicted = paeth(left[byte], above[byte], corner[byte]);
                        pixel[byte].wrapping_sub(predicted)
                    });
                    (left, corner) = (*pixel, *above);
                }
            }
            _ => {
                for (out, pixel) in line.iter_mut().zip(pixels) {
                    *out = std::array::from_fn(|byte| pixel[byte]);
                }
            }
        }
    }
}

/// Appends [`Enlarged`] palette-index scanlines for `rows` of `source` using `ids` and `table`.
fn enlarge_indices(
    ids: &[u16],
    source: Source<'_>,
    rows: Range<usize>,
    table: &[u8],
    Enlarged { side, size }: Enlarged,
    out: &mut Vec<u8>,
) {
    let side = side as usize;
    for (row, ids) in rows.zip(ids.chunks_exact(source.width())) {
        let start = out.len();
        // Build one unfiltered row at full block width, then clip to the output width.
        out.resize(start + 1 + ids.len() * side, 0);
        for (square, &id) in out[start + 1..].chunks_exact_mut(side).zip(ids) {
            square.fill(table[usize::from(id)]);
        }
        out.truncate(start + 1 + size.width as usize);
        let end = out.len();
        for _ in 1..side.min(size.height as usize - row * side) {
            out.extend_from_within(start..end);
        }
    }
}

/// Appends [`Enlarged`] `N`-byte-per-pixel scanlines for `rows`, filtered so repeated pixels and
/// rows become zeros.
fn enlarge_rows<const N: usize>(
    source: Source<'_>,
    rows: Range<usize>,
    Enlarged { side, size }: Enlarged,
    out: &mut Vec<u8>,
) {
    let (side, len) = (side as usize, size.width as usize * N);
    for (row, pixels) in rows.clone().zip(source.rows(rows)) {
        // Sub (1) zeroes repeated horizontal pixels; Up (2) zeroes repeated rows.
        out.push(1);
        let start = out.len();
        out.resize(start + len, 0);
        let mut left = [0; 4];
        let squares = out[start..].chunks_mut(side * N);
        for (square, pixel) in squares.zip(pixels.as_chunks::<4>().0) {
            for (byte, out) in square[..N].iter_mut().enumerate() {
                *out = pixel[byte].wrapping_sub(left[byte]);
            }
            left = *pixel;
        }
        for _ in 1..side.min(size.height as usize - row * side) {
            out.push(2);
            out.resize(out.len() + len, 0);
        }
    }
}

/// PNG Paeth predictor: returns whichever neighbor is closest to `left + above - corner`.
pub(crate) fn paeth(left: u8, above: u8, corner: u8) -> u8 {
    let (a, b, c) = (i16::from(left), i16::from(above), i16::from(corner));
    let (to_left, to_above, to_corner) = ((b - c).abs(), (a - c).abs(), (a + b - 2 * c).abs());
    if to_left <= to_above && to_left <= to_corner {
        left
    } else if to_above <= to_corner {
        above
    } else {
        corner
    }
}

/// Appends a complete PNG chunk whose payload is the concatenation of `parts`.
pub(crate) fn chunk<'a>(
    png: &mut Vec<u8>,
    kind: [u8; 4],
    parts: impl IntoIterator<Item = &'a [u8]>,
) {
    let start = begin_chunk(png, kind);
    for part in parts {
        png.extend_from_slice(part);
    }
    end_chunk(png, start);
}

/// Writes a PNG chunk header placeholder and returns its starting offset in `png`.
fn begin_chunk(png: &mut Vec<u8>, kind: [u8; 4]) -> usize {
    let start = png.len();
    png.extend_from_slice(&[0; 4]);
    png.extend_from_slice(&kind);
    start
}

/// Backfills the length and appends the CRC-32 for the chunk starting at `start`.
fn end_chunk(png: &mut Vec<u8>, start: usize) {
    let len = u32::try_from(png.len() - start - 8).expect("PNG chunk length fits in u32");
    png[start..start + 4].copy_from_slice(&len.to_be_bytes());
    let crc = crc32(&png[start + 4..]);
    png.extend_from_slice(&crc.to_be_bytes());
}

/// Standard PNG CRC-32 (ISO 3309, reflected polynomial `0xedb8_8320`), slicing 8 bytes at a time.
pub(crate) fn crc32(bytes: &[u8]) -> u32 {
    /// `TABLES[n][byte]` is the CRC of `byte` followed by `n` zero bytes.
    static TABLES: [[u32; 256]; 8] = {
        let mut tables = [[0; 256]; 8];
        let mut index = 0;
        while index < 256 {
            #[expect(clippy::cast_possible_truncation, reason = "index is below 256")]
            let mut value = index as u32;
            let mut bit = 0;
            while bit < 8 {
                value = if value & 1 == 1 {
                    0xedb8_8320 ^ (value >> 1)
                } else {
                    value >> 1
                };
                bit += 1;
            }
            tables[0][index] = value;
            index += 1;
        }
        let mut table = 1;
        while table < 8 {
            let mut index = 0;
            while index < 256 {
                let before = tables[table - 1][index];
                tables[table][index] = (before >> 8) ^ tables[0][(before & 0xff) as usize];
                index += 1;
            }
            table += 1;
        }
        tables
    };
    let (words, rest) = bytes.as_chunks::<8>();
    let crc = words.iter().fold(!0_u32, |crc, word| {
        let mixed = u64::from_le_bytes(*word) ^ u64::from(crc);
        (0..8).fold(0, |crc, byte| {
            crc ^ TABLES[7 - byte][(mixed >> (8 * byte) & 0xff) as usize]
        })
    });
    !rest.iter().fold(crc, |crc, &byte| {
        TABLES[0][((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_rng::Rng;

    /// Generates an RGBA image of `size` using `paint(x, y)`.
    fn picture(size: PixelSize, paint: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        (0..size.height)
            .flat_map(|y| (0..size.width).map(move |x| (x, y)))
            .flat_map(|(x, y)| paint(x, y))
            .collect()
    }

    fn source(pixels: &[u8], size: PixelSize) -> Source<'_> {
        Source {
            pixels,
            stride: size.width as usize * 4,
            size,
            opaque: pixels.iter().skip(3).step_by(4).all(|&alpha| alpha == 255),
            enlarged: None,
        }
    }

    fn byte(value: u32) -> u8 {
        value.to_le_bytes()[0]
    }

    /// Encodes and decodes `pixels`, returning `(decoded, exact, color_type, byte_len)`.
    fn round_trip(
        encoder: &mut Encoder,
        pixels: &[u8],
        size: PixelSize,
        fidelity: Fidelity,
        effort: Effort,
    ) -> (Vec<u8>, bool, u8, usize) {
        // Existing contents in `png` should be overwritten.
        let mut png = vec![1, 2, 3];
        let exact = encoder.encode(source(pixels, size), fidelity, effort, &mut png);
        let decoded = crate::png::decode(&png).expect("a valid PNG file");
        assert_eq!(decoded.size(), size);
        (decoded.pixels().to_vec(), exact, png[25], png.len())
    }

    /// Text-like strokes in two tones with a few intermediate shades.
    fn page(x: u32, y: u32) -> [u8; 4] {
        let shade = match (x / 3 * 7 + y / 20 * 13) % 11 {
            0..=2 if y % 20 < 12 => byte(40 + (x % 3) * 60),
            _ => 245,
        };
        [shade, shade, shade.wrapping_sub(4), 255]
    }

    /// Smooth gradient with far more than 256 colors.
    fn sky(x: u32, y: u32) -> [u8; 4] {
        [
            byte(x / 4 + y / 8),
            byte(80 + y / 5),
            byte(200 - x / 7),
            255,
        ]
    }

    /// Gradient with per-pixel grain in each RGB channel, simulating a photograph.
    fn photo(size: PixelSize) -> Vec<u8> {
        let mut pixels = picture(size, sky);
        let mut grain = vec![0; pixels.len()];
        Rng::new(7).fill(&mut grain);
        for (index, (value, grain)) in pixels.iter_mut().zip(grain).enumerate() {
            if index % 4 < 3 {
                *value = value.saturating_add(grain & 7);
            }
        }
        pixels
    }

    #[test]
    fn pictures_read_back_exactly_in_any_size() {
        let mut encoder = Encoder::new();
        for size in [(1, 1), (7, 3), (64, 64), (1, 900), (1200, 700)] {
            let size = PixelSize::new(size.0, size.1);
            for (name, paint) in [
                ("page", page as fn(u32, u32) -> [u8; 4]),
                ("sky", sky),
                ("glass", |x, y| [byte(x), byte(y), byte(x ^ y), byte(x * y)]),
            ] {
                let pixels = picture(size, paint);
                for effort in [Effort::Balanced, Effort::Thorough] {
                    let (decoded, exact, ..) =
                        round_trip(&mut encoder, &pixels, size, Fidelity::Exact, effort);
                    assert!(exact);
                    assert!(decoded == pixels, "{name} at {size}, {effort:?}");
                }
            }
        }
    }

    #[test]
    fn few_colors_go_by_palette_and_many_do_not() {
        let mut encoder = Encoder::new();
        let size = PixelSize::new(600, 400);
        let pages = picture(size, page);
        let (_, _, kind, len) = round_trip(
            &mut encoder,
            &pages,
            size,
            Fidelity::Exact,
            Effort::Balanced,
        );
        assert_eq!(kind, Colors::Palette.code());
        // Should beat plain zlib-compressed RGB.
        let rgb: Vec<u8> = pages
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|&[r, g, b, _]| [r, g, b])
            .collect();
        let plain = miniz_oxide::deflate::compress_to_vec_zlib(&rgb, 4).len();
        assert!(len < plain * 3 / 4, "{len} against {plain}");

        let photo = photo(size);
        let (_, _, kind, exact_len) = round_trip(
            &mut encoder,
            &photo,
            size,
            Fidelity::Exact,
            Effort::Balanced,
        );
        assert_eq!(kind, Colors::Rgb.code());
        // Quantizing to a palette shrinks the file while staying visually close.
        let (decoded, exact, kind, near_len) =
            round_trip(&mut encoder, &photo, size, Fidelity::Near, Effort::Balanced);
        assert!(!exact);
        assert_eq!(kind, Colors::Palette.code());
        assert!(near_len * 2 < exact_len, "{near_len} against {exact_len}");
        let worst = decoded
            .iter()
            .zip(&photo)
            .map(|(shown, pixel)| shown.abs_diff(*pixel))
            .max()
            .unwrap();
        assert!(worst <= 16, "{worst}");
    }

    #[test]
    fn gradients_stay_exact_where_that_is_smaller() {
        let mut encoder = Encoder::new();
        let size = PixelSize::new(600, 400);
        let gradient = picture(size, sky);
        let (decoded, exact, kind, len) = round_trip(
            &mut encoder,
            &gradient,
            size,
            Fidelity::Near,
            Effort::Balanced,
        );
        assert!(exact && decoded == gradient);
        assert_eq!(kind, Colors::Rgb.code());
        assert!(len < 10_000, "{len}");
    }

    #[test]
    fn near_pictures_of_few_colors_are_exact() {
        let mut encoder = Encoder::new();
        let size = PixelSize::new(900, 300);
        let pixels = picture(size, page);
        let (decoded, exact, ..) = round_trip(
            &mut encoder,
            &pixels,
            size,
            Fidelity::Near,
            Effort::Balanced,
        );
        assert!(exact && decoded == pixels);
    }

    #[test]
    fn photos_and_translucent_pictures_survive_being_near() {
        let mut encoder = Encoder::new();
        let size = PixelSize::new(700, 400);
        let mut noise = vec![0; 700 * 400 * 4];
        Rng::new(3).fill(&mut noise);
        // Translucent images with too many colors for a palette stay lossless RGBA.
        let (decoded, exact, kind, _) =
            round_trip(&mut encoder, &noise, size, Fidelity::Near, Effort::Balanced);
        assert!(exact && decoded == noise);
        assert_eq!(kind, Colors::Rgba.code());
        for pixel in noise.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
        let (decoded, exact, kind, _) =
            round_trip(&mut encoder, &noise, size, Fidelity::Near, Effort::Balanced);
        assert!(!exact && decoded != noise);
        assert_eq!(kind, Colors::Palette.code());
    }

    #[test]
    fn small_pictures_do_not_pay_for_a_large_palette() {
        let mut encoder = Encoder::new();
        // 32×8 smooth ramp of 256 colors: a PLTE chunk alone would cost 768 bytes.
        let size = PixelSize::new(32, 8);
        let ramp = picture(size, |x, y| [byte(y * 32 + x), 0, 0, 255]);
        let (decoded, exact, kind, len) =
            round_trip(&mut encoder, &ramp, size, Fidelity::Near, Effort::Balanced);
        assert!(exact && decoded == ramp);
        assert_eq!(kind, Colors::Rgb.code());
        assert!(len < 400, "{len}");
    }

    #[test]
    fn rows_may_be_apart() {
        let mut encoder = Encoder::new();
        let whole = PixelSize::new(50, 40);
        let pixels = picture(whole, sky);
        let size = PixelSize::new(20, 10);
        let part = Source {
            pixels: &pixels[(5 * 50 + 7) * 4..],
            stride: 50 * 4,
            size,
            opaque: true,
            enlarged: None,
        };
        for fidelity in [Fidelity::Exact, Fidelity::Near] {
            let mut png = Vec::new();
            encoder.encode(part, fidelity, Effort::Balanced, &mut png);
            let decoded = crate::png::decode(&png).unwrap();
            assert_eq!(decoded.pixels(), picture(size, |x, y| sky(x + 7, y + 5)));
        }
    }

    #[test]
    fn pixels_become_squares_cut_off_at_the_edges() {
        let mut encoder = Encoder::new();
        let mut noise = vec![0; 300 * 200 * 4];
        Rng::new(11).fill(&mut noise);
        for (small, side, shown) in [((5, 4), 3, (14, 10)), ((300, 200), 4, (1199, 797))] {
            let small = PixelSize::new(small.0, small.1);
            let size = PixelSize::new(shown.0, shown.1);
            let opaque = picture(small, page);
            let len = usize::try_from(small.area()).unwrap() * 4;
            // Test both an opaque low-color image and translucent noise exceeding palette size.
            for pixels in [&opaque, &noise[..len]] {
                let source = Source {
                    enlarged: Some(Enlarged { side, size }),
                    ..source(pixels, small)
                };
                let mut png = Vec::new();
                let exact = encoder.encode(source, Fidelity::Near, Effort::Balanced, &mut png);
                assert!(!exact);
                let decoded = crate::png::decode(&png).expect("a valid PNG file");
                assert_eq!(decoded.size(), size);
                let expected = picture(size, |x, y| {
                    let at = (y / side * small.width + x / side) as usize * 4;
                    pixels[at..at + 4].try_into().unwrap()
                });
                assert!(decoded.pixels() == expected, "{small} to {size}");
            }
        }
    }

    #[test]
    fn crcs_match_the_standard_at_any_length() {
        // Standard CRC-32/ISO-HDLC check value, empty input, and 8-byte slicing path.
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(&[0; 32]), 0x190a_55ad);
    }

    #[test]
    #[should_panic(expected = "cannot encode an empty picture")]
    fn empty_pictures_are_refused() {
        let size = PixelSize::new(0, 4);
        let source = source(&[], size);
        Encoder::new().encode(source, Fidelity::Exact, Effort::Balanced, &mut Vec::new());
    }
}
