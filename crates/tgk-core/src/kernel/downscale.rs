//! Area-averaging image downscaler used for dynamic resolution scaling.

use std::ops::Range;

use crate::geometry::PixelSize;
use crate::pixel::PixelFormat;

/// Fixed-point weight sum per output pixel along each axis (`1.0` in 12-bit fixed point).
const ONE: u32 = 1 << 12;

/// Minimum source pixels per thread when downscaling (~512K pixels).
const BAND_PIXELS: u64 = 1 << 19;

/// Reusable area-averaging downscaler for straight-alpha RGBA8 images.
///
/// Each output pixel averages the source pixels it covers, weighted by overlap area. Exact 2×,
/// 3×, and 4× reductions use specialized box filters; all other ratios use a separable area
/// filter with 12-bit fixed-point weights (accurate within ±1 level of exact floating-point
/// averaging).
///
/// Color channels are weighted by alpha so transparent pixels do not darken their neighbors.
/// When the input is known to be fully opaque, pass `opaque = true` to take a faster path that
/// skips alpha weighting. Output is written directly in RGBA8, RGB8, or BGRA8 without an extra
/// conversion pass.
///
/// Filter tables and scratch rows are allocated once on construction and reused across frames.
/// Large frames are downscaled on several threads at once.
///
/// ```
/// use tgk_core::kernel::Downscaler;
/// use tgk_core::{PixelFormat, PixelSize};
///
/// // Two opaque pixels (black and white) average to mid-gray RGB.
/// let mut downscaler = Downscaler::new(PixelSize::new(2, 1), PixelSize::new(1, 1));
/// let mut gray = [0; 3];
/// downscaler.run(&[0, 0, 0, 255, 255, 255, 255, 255], &mut gray, PixelFormat::Rgb8, true);
/// assert_eq!(gray, [128, 128, 128]);
/// ```
#[derive(Debug, Clone)]
pub struct Downscaler {
    plan: Plan,
    scratch: Vec<Scratch>,
}

#[derive(Debug, Clone)]
struct Plan {
    src: PixelSize,
    dst: PixelSize,
    method: Method,
    columns: Axis,
    rows: Axis,
}

/// Per-band scratch buffers for the separable area filter.
#[derive(Debug, Clone)]
struct Scratch {
    /// Ring buffer of horizontally filtered source rows (opaque path).
    filtered: Vec<[u32; 4]>,
    /// Ring buffer of horizontally filtered source rows with 64-bit sums (alpha path).
    filtered_wide: Vec<[u64; 4]>,
    /// Source row index currently cached in each ring slot.
    slots: Vec<Option<usize>>,
    sums: Vec<[u32; 4]>,
    sums_wide: Vec<[u64; 4]>,
}

impl Scratch {
    fn new(plan: &Plan) -> Self {
        let (width, slots) = if plan.method == Method::Area {
            (plan.dst.width as usize, plan.rows.taps)
        } else {
            (0, 0)
        };
        Self {
            filtered: vec![[0; 4]; width * slots],
            filtered_wide: vec![[0; 4]; width * slots],
            slots: vec![None; slots],
            sums: vec![[0; 4]; width],
            sums_wide: vec![[0; 4]; width],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    /// Exact `K×K` box filter for integer factors 2, 3, or 4.
    Box(usize),
    /// General separable area filter.
    Area,
}

/// Precomputed 1D filter taps for one axis, with weights summing to [`ONE`] per output pixel.
///
/// All output pixels are padded to the same tap count (`taps`) with zero weights so the inner
/// loops have constant trip counts.
#[derive(Debug, Clone, Default)]
struct Axis {
    taps: usize,
    first: Vec<usize>,
    weights: Vec<u32>,
}

impl Axis {
    fn new(src: u32, dst: u32) -> Self {
        let (src_len, dst_len) = (u64::from(src), u64::from(dst));
        let mut spans: Vec<(u64, Range<usize>)> = Vec::with_capacity(dst as usize);
        let mut exact: Vec<u32> = Vec::new();
        for out in 0..dst_len {
            // Scale coordinates so each source pixel has length `dst_len` and each output pixel
            // covers `[out * src_len, (out + 1) * src_len)`.
            let (start, end) = (out * src_len, (out + 1) * src_len);
            let mut first = None;
            let begin = exact.len();
            let (mut covered, mut assigned) = (0, 0);
            for pixel in start / dst_len..=(end - 1) / dst_len {
                covered += end.min((pixel + 1) * dst_len) - start.max(pixel * dst_len);
                // Cumulative rounding ensures the weights sum to exactly ONE.
                let cumulative = u32::try_from((u64::from(ONE) * covered + src_len / 2) / src_len)
                    .expect("cumulative weight never exceeds ONE");
                let weight = cumulative - assigned;
                assigned = cumulative;
                if weight > 0 || first.is_some() {
                    first.get_or_insert(pixel);
                    exact.push(weight);
                }
            }
            while exact.len() > begin && exact.last() == Some(&0) {
                exact.pop();
            }
            spans.push((first.unwrap_or(start / dst_len), begin..exact.len()));
        }
        let taps = spans
            .iter()
            .map(|(_, weights)| weights.len())
            .max()
            .unwrap_or(1);
        let mut axis = Self {
            taps,
            first: Vec::with_capacity(spans.len()),
            weights: Vec::with_capacity(spans.len() * taps),
        };
        for (first, weights) in spans {
            let weights = &exact[weights];
            let first = usize::try_from(first).expect("pixel index fits in usize");
            // Shift the tap window left near the far edge so padded taps stay in bounds.
            let shift = (first + taps).saturating_sub(src as usize);
            axis.first.push(first - shift);
            axis.weights.extend(std::iter::repeat_n(0, shift));
            axis.weights.extend_from_slice(weights);
            axis.weights
                .extend(std::iter::repeat_n(0, taps - shift - weights.len()));
        }
        axis
    }

    fn weights(&self, out: usize) -> &[u32] {
        &self.weights[out * self.taps..][..self.taps]
    }
}

impl Downscaler {
    /// Creates a downscaler from `src` to `dst` pixels.
    ///
    /// # Panics
    ///
    /// Panics if either size is empty or if `dst` is larger than `src` in either dimension.
    #[must_use]
    pub fn new(src: PixelSize, dst: PixelSize) -> Self {
        assert!(
            !src.is_empty()
                && !dst.is_empty()
                && dst.width <= src.width
                && dst.height <= src.height,
            "cannot downscale {src} to {dst}"
        );
        let method = [2, 3, 4]
            .into_iter()
            .find(|&factor| src.width == dst.width * factor && src.height == dst.height * factor)
            .map_or(Method::Area, |factor| Method::Box(factor as usize));
        let (columns, rows) = match method {
            Method::Box(_) => (Axis::default(), Axis::default()),
            Method::Area => (
                Axis::new(src.width, dst.width),
                Axis::new(src.height, dst.height),
            ),
        };
        let plan = Plan {
            src,
            dst,
            method,
            columns,
            rows,
        };
        let scratch = vec![Scratch::new(&plan)];
        Self { plan, scratch }
    }

    /// Source image dimensions in pixels.
    #[must_use]
    pub fn src_size(&self) -> PixelSize {
        self.plan.src
    }

    /// Destination image dimensions in pixels.
    #[must_use]
    pub fn dst_size(&self) -> PixelSize {
        self.plan.dst
    }

    /// Downscales tightly packed straight-alpha RGBA8 pixels from `src` into `dst` in `format`.
    ///
    /// Set `opaque` to `true` when every source pixel has `alpha == 255` to take a faster path
    /// that skips alpha weighting and emits opaque output. Large images are split across threads.
    ///
    /// # Panics
    ///
    /// Panics if `src` or `dst` does not match the configured dimensions and pixel format.
    pub fn run(&mut self, src: &[u8], dst: &mut [u8], format: PixelFormat, opaque: bool) {
        let bands = crate::parallel::share(self.plan.src.area(), BAND_PIXELS);
        self.run_in_bands(src, dst, format, opaque, bands);
    }

    /// Like [`Downscaler::run`], but splits output rows across up to `bands` parallel threads.
    ///
    /// The first band runs on the calling thread and additional bands run on scoped worker
    /// threads. Passing `bands <= 1` runs entirely inline with no thread overhead.
    ///
    /// # Panics
    ///
    /// Panics if `src` or `dst` does not match the configured dimensions and pixel format.
    pub fn run_in_bands(
        &mut self,
        src: &[u8],
        dst: &mut [u8],
        format: PixelFormat,
        opaque: bool,
        bands: usize,
    ) {
        let plan = &self.plan;
        assert_eq!(
            src.len() as u64,
            plan.src.area() * 4,
            "source buffer length does not match {} RGBA8 image",
            plan.src
        );
        assert_eq!(
            dst.len() as u64,
            plan.dst.area() * format.bytes_per_pixel() as u64,
            "destination buffer length does not match {} {format} image",
            plan.dst
        );
        let (src, _) = src.as_chunks::<4>();
        let height = plan.dst.height as usize;
        let rows_per_band = height.div_ceil(bands.clamp(1, height));
        let bands = height.div_ceil(rows_per_band);
        while self.scratch.len() < bands {
            self.scratch.push(Scratch::new(&self.plan));
        }
        let plan = &self.plan;
        let stride = plan.dst.width as usize * format.bytes_per_pixel();
        let work = dst
            .chunks_mut(rows_per_band * stride)
            .zip(self.scratch.iter_mut())
            .enumerate();
        crate::parallel::run_at_once(work, |(band, (dst, scratch))| {
            plan.band(scratch, src, dst, band * rows_per_band, format, opaque);
        });
    }
}

impl Plan {
    fn band(
        &self,
        scratch: &mut Scratch,
        src: &[[u8; 4]],
        dst: &mut [u8],
        start: usize,
        format: PixelFormat,
        opaque: bool,
    ) {
        let rows = (start, scratch);
        match (format, opaque) {
            (PixelFormat::Rgba8, true) => self.dispatch::<true>(rows, src, dst, 4, put_rgba),
            (PixelFormat::Rgba8, false) => self.dispatch::<false>(rows, src, dst, 4, put_rgba),
            (PixelFormat::Rgb8, true) => self.dispatch::<true>(rows, src, dst, 3, put_rgb),
            (PixelFormat::Rgb8, false) => self.dispatch::<false>(rows, src, dst, 3, put_rgb),
            (PixelFormat::Bgra8, true) => self.dispatch::<true>(rows, src, dst, 4, put_bgra),
            (PixelFormat::Bgra8, false) => self.dispatch::<false>(rows, src, dst, 4, put_bgra),
        }
    }

    fn dispatch<const OPAQUE: bool>(
        &self,
        (start, scratch): (usize, &mut Scratch),
        src: &[[u8; 4]],
        dst: &mut [u8],
        bpp: usize,
        put: impl Fn(&mut [u8], [u8; 4]),
    ) {
        match (self.method, OPAQUE) {
            (Method::Box(2), _) => self.run_box::<2, OPAQUE>(start, src, dst, bpp, put),
            (Method::Box(3), _) => self.run_box::<3, OPAQUE>(start, src, dst, bpp, put),
            (Method::Box(_), _) => self.run_box::<4, OPAQUE>(start, src, dst, bpp, put),
            (Method::Area, true) => self.run_area_opaque(scratch, start, src, dst, bpp, put),
            (Method::Area, false) => self.run_area_alpha(scratch, start, src, dst, bpp, put),
        }
    }

    fn run_box<const K: usize, const OPAQUE: bool>(
        &self,
        start: usize,
        src: &[[u8; 4]],
        dst: &mut [u8],
        bpp: usize,
        put: impl Fn(&mut [u8], [u8; 4]),
    ) {
        let width = self.src.width as usize;
        let area = u64::try_from(K * K).expect("box filter is at most 4×4");
        let out_stride = self.dst.width as usize * bpp;
        for (offset, out_row) in dst.chunks_exact_mut(out_stride).enumerate() {
            let row = start + offset;
            let lines: [&[[u8; 4]]; K] =
                std::array::from_fn(|line| &src[(row * K + line) * width..][..width]);
            for (column, out) in out_row.chunks_exact_mut(bpp).enumerate() {
                let mut sums = [0_u32; 4];
                for line in lines {
                    for pixel in &line[column * K..][..K] {
                        accumulate::<OPAQUE>(&mut sums, 1, *pixel);
                    }
                }
                put(out, finish::<OPAQUE>(sums.map(u64::from), area));
            }
        }
    }

    /// Separable area filter for opaque images using 32-bit accumulators.
    ///
    /// Each source row is horizontally filtered once into a ring buffer and reused across output
    /// rows that overlap it.
    fn run_area_opaque(
        &self,
        scratch: &mut Scratch,
        start: usize,
        src: &[[u8; 4]],
        dst: &mut [u8],
        bpp: usize,
        put: impl Fn(&mut [u8], [u8; 4]),
    ) {
        let (width, out_width) = (self.src.width as usize, self.dst.width as usize);
        scratch.slots.fill(None);
        for (offset, out_row) in dst.chunks_exact_mut(out_width * bpp).enumerate() {
            let row = start + offset;
            scratch.sums.fill([0; 4]);
            let first = self.rows.first[row];
            for (tap, &weight) in self.rows.weights(row).iter().enumerate() {
                if weight == 0 {
                    continue;
                }
                let line = first + tap;
                let slot = line % self.rows.taps;
                let filtered = &mut scratch.filtered[slot * out_width..][..out_width];
                if scratch.slots[slot] != Some(line) {
                    filter_opaque(&self.columns, &src[line * width..][..width], filtered);
                    scratch.slots[slot] = Some(line);
                }
                for (sums, filtered) in scratch.sums.iter_mut().zip(filtered.iter()) {
                    for channel in 0..4 {
                        sums[channel] += weight * filtered[channel];
                    }
                }
            }
            // Combined weights across both axes sum to ONE^2 == 2^24, so rounding is a bit shift.
            for (out, sums) in out_row.chunks_exact_mut(bpp).zip(&scratch.sums) {
                let byte = |sum: u32| u8::try_from((sum + (1 << 23)) >> 24).unwrap_or(u8::MAX);
                put(out, [byte(sums[0]), byte(sums[1]), byte(sums[2]), 255]);
            }
        }
    }

    /// Separable area filter with alpha-weighted 64-bit accumulators.
    fn run_area_alpha(
        &self,
        scratch: &mut Scratch,
        start: usize,
        src: &[[u8; 4]],
        dst: &mut [u8],
        bpp: usize,
        put: impl Fn(&mut [u8], [u8; 4]),
    ) {
        let (width, out_width) = (self.src.width as usize, self.dst.width as usize);
        let area = u64::from(ONE) * u64::from(ONE);
        scratch.slots.fill(None);
        for (offset, out_row) in dst.chunks_exact_mut(out_width * bpp).enumerate() {
            let row = start + offset;
            scratch.sums_wide.fill([0; 4]);
            let first = self.rows.first[row];
            for (tap, &weight) in self.rows.weights(row).iter().enumerate() {
                if weight == 0 {
                    continue;
                }
                let line = first + tap;
                let slot = line % self.rows.taps;
                let filtered = &mut scratch.filtered_wide[slot * out_width..][..out_width];
                if scratch.slots[slot] != Some(line) {
                    filter_alpha(&self.columns, &src[line * width..][..width], filtered);
                    scratch.slots[slot] = Some(line);
                }
                let weight = u64::from(weight);
                for (sums, filtered) in scratch.sums_wide.iter_mut().zip(filtered.iter()) {
                    for channel in 0..4 {
                        sums[channel] += weight * filtered[channel];
                    }
                }
            }
            for (out, sums) in out_row.chunks_exact_mut(bpp).zip(&scratch.sums_wide) {
                put(out, finish::<false>(*sums, area));
            }
        }
    }
}

fn filter_opaque(columns: &Axis, line: &[[u8; 4]], out: &mut [[u32; 4]]) {
    match columns.taps {
        1 => filter_opaque_taps::<1>(columns, line, out),
        2 => filter_opaque_taps::<2>(columns, line, out),
        3 => filter_opaque_taps::<3>(columns, line, out),
        4 => filter_opaque_taps::<4>(columns, line, out),
        5 => filter_opaque_taps::<5>(columns, line, out),
        6 => filter_opaque_taps::<6>(columns, line, out),
        taps => {
            for ((out, &first), weights) in out
                .iter_mut()
                .zip(&columns.first)
                .zip(columns.weights.chunks_exact(taps))
            {
                let mut sums = [0; 4];
                for (pixel, &weight) in line[first..][..taps].iter().zip(weights) {
                    accumulate::<true>(&mut sums, weight, *pixel);
                }
                *out = sums;
            }
        }
    }
}

/// Const-generic horizontal filter specialized for `T` taps so LLVM unrolls and vectorizes it.
fn filter_opaque_taps<const T: usize>(columns: &Axis, line: &[[u8; 4]], out: &mut [[u32; 4]]) {
    let (weights, _) = columns.weights.as_chunks::<T>();
    for ((out, &first), weights) in out.iter_mut().zip(&columns.first).zip(weights) {
        let mut sums = [0; 4];
        for (pixel, &weight) in line[first..][..T].iter().zip(weights) {
            for channel in 0..4 {
                sums[channel] += weight * u32::from(pixel[channel]);
            }
        }
        *out = sums;
    }
}

/// Horizontal filter for images with alpha; products can reach ~2^28 so 64-bit sums prevent
/// overflow during vertical accumulation.
fn filter_alpha(columns: &Axis, line: &[[u8; 4]], out: &mut [[u64; 4]]) {
    let taps = columns.taps;
    for ((out, &first), weights) in out
        .iter_mut()
        .zip(&columns.first)
        .zip(columns.weights.chunks_exact(taps))
    {
        let mut sums = [0; 4];
        for (pixel, &weight) in line[first..][..taps].iter().zip(weights) {
            let weighted = u64::from(weight) * u64::from(pixel[3]);
            for channel in 0..3 {
                sums[channel] += weighted * u64::from(pixel[channel]);
            }
            sums[3] += weighted;
        }
        *out = sums;
    }
}

/// Minimum source pixels per thread for [`shrink`] (about 0.2 ms of work).
const SHRINK_PIXELS: u64 = 1 << 19;

/// Output dimensions of [`shrink`] for a `size` image divided by `divisor`.
#[must_use]
pub fn shrunk(size: PixelSize, divisor: u32) -> PixelSize {
    PixelSize::new(size.width.div_ceil(divisor), size.height.div_ceil(divisor))
}

/// Downscales an image's width and height by an integer factor.
///
/// Each `divisor` × `divisor` block of pixels is averaged into one output pixel, preserving
/// repeating patterns so images with sharp edges compress much better than with fractional
/// scaling ratios. Blocks along the right and bottom edges may be smaller when `size` is not
/// evenly divisible by `divisor`.
///
/// `src` holds straight-alpha RGBA8 pixels of dimensions `size`, with rows `stride` bytes apart.
/// `dst` receives the tightly packed output of size [`shrunk`]. Set `opaque` to `true` when every
/// source pixel is opaque. Large images are processed across multiple threads.
///
/// ```
/// use tgk_core::PixelSize;
/// use tgk_core::kernel::{shrink, shrunk};
///
/// // Three gray pixels in a row; the last forms a 1-pixel partial block.
/// let row = [10, 10, 10, 255, 20, 20, 20, 255, 90, 90, 90, 255];
/// let size = PixelSize::new(3, 1);
/// assert_eq!(shrunk(size, 2), PixelSize::new(2, 1));
/// let mut half = [0; 8];
/// shrink(&row, 12, size, 2, true, &mut half);
/// assert_eq!(half, [15, 15, 15, 255, 90, 90, 90, 255]);
/// ```
///
/// # Panics
///
/// Panics if `size` is empty, `divisor` is zero, or a buffer does not match the expected size.
pub fn shrink(
    src: &[u8],
    stride: usize,
    size: PixelSize,
    divisor: u32,
    opaque: bool,
    dst: &mut [u8],
) {
    let small = shrunk(size, divisor);
    assert!(!size.is_empty(), "cannot shrink an empty picture");
    assert_eq!(
        dst.len() as u64,
        small.area() * 4,
        "destination buffer length does not match {small} RGBA8 image"
    );
    let (height, divisor) = (size.height as usize, divisor as usize);
    let len = size.width as usize * 4;
    let out_len = small.width as usize * 4;
    let threads = crate::parallel::share(size.area(), SHRINK_PIXELS);
    let rows = (small.height as usize).div_ceil(threads);
    let work = dst.chunks_mut(rows * out_len).enumerate();
    crate::parallel::run_at_once(work, |(band, dst)| {
        for (row, out) in (band * rows..).zip(dst.chunks_exact_mut(out_len)) {
            let lines = row * divisor..((row + 1) * divisor).min(height);
            let lines = lines.map(|line| src[line * stride..][..len].as_chunks::<4>().0);
            match (divisor, opaque) {
                (2, true) => shrink_row::<2, true>(lines, out),
                (3, true) => shrink_row::<3, true>(lines, out),
                (4, true) => shrink_row::<4, true>(lines, out),
                (_, true) => average_squares::<true>(&lines, divisor, out),
                (_, false) => average_squares::<false>(&lines, divisor, out),
            }
        }
    });
}

/// Averages `K` × `K` pixel blocks across `lines`, specializing on `K` for faster codegen.
fn shrink_row<'a, const K: usize, const OPAQUE: bool>(
    lines: impl Iterator<Item = &'a [[u8; 4]]> + Clone,
    out: &mut [u8],
) {
    let mut rows: [&[[u8; 4]]; K] = [&[]; K];
    let mut count = 0;
    for (row, line) in rows.iter_mut().zip(lines.clone()) {
        *row = line;
        count += 1;
    }
    let width = rows[0].len();
    let whole = if count == K { width / K } else { 0 };
    let (squares, rest) = out.split_at_mut(whole * 4);
    let area = (K * K) as u64;
    for (column, out) in squares.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let mut sums = [0_u32; 4];
        for row in rows {
            for pixel in &row[column * K..][..K] {
                accumulate::<OPAQUE>(&mut sums, 1, *pixel);
            }
        }
        *out = finish::<OPAQUE>(sums.map(u64::from), area);
    }
    average_squares::<OPAQUE>(&lines.map(|line| &line[whole * K..]), K, rest);
}

/// Averages blocks up to `side` pixels wide across `lines`, handling partial edge blocks.
fn average_squares<'a, const OPAQUE: bool>(
    lines: &(impl Iterator<Item = &'a [[u8; 4]]> + Clone),
    side: usize,
    out: &mut [u8],
) {
    for (column, out) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (mut sums, mut count) = ([0_u64; 4], 0);
        for line in lines.clone() {
            let end = ((column + 1) * side).min(line.len());
            for pixel in &line[column * side..end] {
                let mut square = [0; 4];
                accumulate::<OPAQUE>(&mut square, 1, *pixel);
                for (sum, value) in sums.iter_mut().zip(square) {
                    *sum += u64::from(value);
                }
                count += 1;
            }
        }
        *out = finish::<OPAQUE>(sums, count);
    }
}

#[inline]
fn accumulate<const OPAQUE: bool>(sums: &mut [u32; 4], weight: u32, pixel: [u8; 4]) {
    if OPAQUE {
        for channel in 0..3 {
            sums[channel] += weight * u32::from(pixel[channel]);
        }
    } else {
        let weighted = weight * u32::from(pixel[3]);
        for channel in 0..3 {
            sums[channel] += weighted * u32::from(pixel[channel]);
        }
        sums[3] += weighted;
    }
}

#[inline]
fn finish<const OPAQUE: bool>(sums: [u64; 4], area: u64) -> [u8; 4] {
    let byte = |value: u64| u8::try_from(value).unwrap_or(u8::MAX);
    if OPAQUE {
        let color = |channel: usize| byte((sums[channel] + area / 2) / area);
        return [color(0), color(1), color(2), 255];
    }
    let alpha = sums[3];
    if alpha == 0 {
        return [0; 4];
    }
    let color = |channel: usize| byte((sums[channel] + alpha / 2) / alpha);
    [
        color(0),
        color(1),
        color(2),
        byte((alpha + area / 2) / area),
    ]
}

fn put_rgba(out: &mut [u8], [red, green, blue, alpha]: [u8; 4]) {
    out.copy_from_slice(&[red, green, blue, alpha]);
}

fn put_rgb(out: &mut [u8], [red, green, blue, _]: [u8; 4]) {
    out.copy_from_slice(&[red, green, blue]);
}

fn put_bgra(out: &mut [u8], [red, green, blue, alpha]: [u8; 4]) {
    out.copy_from_slice(&[blue, green, red, alpha]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::reference;
    use crate::test_rng::Rng;

    /// Straight RGBA pixels: opaque, or with some translucent and transparent ones.
    fn image(rng: &mut Rng, size: PixelSize, translucent: bool) -> Vec<u8> {
        let mut pixels = vec![0; usize::try_from(size.area()).unwrap() * 4];
        rng.fill(&mut pixels);
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel[3] = if !translucent || rng.below(3) == 0 {
                255
            } else {
                [0, 1, 128, rng.byte()][rng.index(4)]
            };
        }
        pixels
    }

    fn largest_difference(a: &[u8], b: &[u8]) -> u8 {
        assert_eq!(a.len(), b.len());
        a.iter()
            .zip(b)
            .map(|(x, y)| x.abs_diff(*y))
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn taps_cover_every_source_pixel_with_weights_summing_to_one() {
        for (src, dst) in [(10, 7), (1600, 1120), (1000, 350), (7, 7), (5, 1), (100, 3)] {
            let axis = Axis::new(src, dst);
            assert_eq!(axis.first.len(), dst as usize);
            assert_eq!(axis.weights.len(), dst as usize * axis.taps);
            let mut covered = vec![false; src as usize];
            for out in 0..dst as usize {
                let weights = axis.weights(out);
                assert_eq!(weights.iter().sum::<u32>(), ONE, "{src} → {dst}: {out}");
                let first = axis.first[out];
                assert!(
                    first + axis.taps <= src as usize,
                    "{src} → {dst}: {out} reads past the end"
                );
                for (tap, &weight) in weights.iter().enumerate() {
                    covered[first + tap] |= weight > 0;
                }
            }
            assert!(
                covered.iter().all(|&covered| covered),
                "{src} → {dst} leaves pixels out"
            );
        }
        // An output pixel covering r source pixels touches at most ⌈r⌉ + 1 of them.
        assert_eq!(Axis::new(1600, 1360).taps, 3);
        assert_eq!(Axis::new(1600, 1120).taps, 3);
        assert_eq!(Axis::new(1000, 350).taps, 4);
        assert_eq!(Axis::new(1000, 500).taps, 2);
    }

    #[test]
    fn box_filters_average_exactly() {
        let mut rng = Rng::new(0x5eed_0201);
        for factor in [2, 3, 4] {
            for translucent in [false, true] {
                let dst_size = PixelSize::new(5, 3);
                let src_size = PixelSize::new(5 * factor, 3 * factor);
                let src = image(&mut rng, src_size, translucent);
                let mut downscaler = Downscaler::new(src_size, dst_size);
                assert_eq!(downscaler.plan.method, Method::Box(factor as usize));
                let mut fast = vec![0; 5 * 3 * 4];
                downscaler.run(&src, &mut fast, PixelFormat::Rgba8, !translucent);
                let exact = reference::downscale(&src, src_size, dst_size, PixelFormat::Rgba8);
                assert_eq!(fast, exact, "{factor}× box, translucent: {translucent}");
            }
        }
    }

    #[test]
    fn shrinking_averages_squares_cut_short_at_the_edges() {
        let mut rng = Rng::new(0x5eed_0203);
        for divisor in [2, 3, 4, 5] {
            for (width, height) in [(21, 10), (20, 12), (1, 1), (3, 70), (1500, 900)] {
                for opaque in [false, true] {
                    let size = PixelSize::new(width, height);
                    // Pad each row by three extra pixels to exercise non-tight strides.
                    let padded = PixelSize::new(width + 3, height);
                    let src = image(&mut rng, padded, !opaque);
                    let small = shrunk(size, divisor);
                    let mut shrunken = vec![0; usize::try_from(small.area()).unwrap() * 4];
                    let stride = padded.width as usize * 4;
                    shrink(&src, stride, size, divisor, opaque, &mut shrunken);
                    let at = |x: u32, y: u32| {
                        let start = y as usize * stride + x as usize * 4;
                        <[u8; 4]>::try_from(&src[start..start + 4]).unwrap()
                    };
                    // Spot-check large images and verify every pixel of small ones.
                    let step = small.width / 40 + 1;
                    for (x, y) in (0..small.height)
                        .step_by(step as usize)
                        .flat_map(|y| (0..small.width).step_by(step as usize).map(move |x| (x, y)))
                    {
                        let columns = x * divisor..((x + 1) * divisor).min(width);
                        let rows = y * divisor..((y + 1) * divisor).min(height);
                        let part =
                            PixelSize::new(columns.end - columns.start, rows.end - rows.start);
                        let square: Vec<u8> = rows
                            .flat_map(|y| columns.clone().flat_map(move |x| at(x, y)))
                            .collect();
                        let one = PixelSize::new(1, 1);
                        let exact = reference::downscale(&square, part, one, PixelFormat::Rgba8);
                        let shown = &shrunken[(y * small.width + x) as usize * 4..][..4];
                        assert_eq!(shown, exact, "({x}, {y}) of {size} by {divisor}");
                    }
                }
            }
        }
    }

    #[test]
    fn area_filter_is_within_one_level_of_exact() {
        let mut rng = Rng::new(0x5eed_0202);
        for round in 0..200 {
            let src_size = PixelSize::new(1 + rng.below(40), 1 + rng.below(40));
            let dst_size = PixelSize::new(
                1 + rng.below(src_size.width),
                1 + rng.below(src_size.height),
            );
            let translucent = round % 2 == 1;
            let src = image(&mut rng, src_size, translucent);
            for format in [PixelFormat::Rgba8, PixelFormat::Rgb8, PixelFormat::Bgra8] {
                let mut downscaler = Downscaler::new(src_size, dst_size);
                let mut fast =
                    vec![0; usize::try_from(dst_size.area()).unwrap() * format.bytes_per_pixel()];
                downscaler.run(&src, &mut fast, format, !translucent);
                let exact = reference::downscale(&src, src_size, dst_size, format);
                assert!(
                    largest_difference(&fast, &exact) <= 1,
                    "{src_size} → {dst_size} {format}, translucent: {translucent}"
                );
            }
        }
    }

    #[test]
    fn bands_make_the_same_picture_as_one() {
        let mut rng = Rng::new(0x5eed_0303);
        // Box filters, and the area filter, whose bands each start a ring of their own.
        let sizes = [
            (PixelSize::new(64, 48), PixelSize::new(32, 24)),
            (PixelSize::new(90, 60), PixelSize::new(30, 20)),
            (PixelSize::new(97, 71), PixelSize::new(34, 25)),
            (PixelSize::new(40, 33), PixelSize::new(40, 33)),
            (PixelSize::new(120, 7), PixelSize::new(50, 3)),
        ];
        for (round, (src_size, dst_size)) in sizes.into_iter().enumerate() {
            let translucent = round % 2 == 1;
            let src = image(&mut rng, src_size, translucent);
            for format in [PixelFormat::Rgba8, PixelFormat::Rgb8, PixelFormat::Bgra8] {
                let len = usize::try_from(dst_size.area()).unwrap() * format.bytes_per_pixel();
                let mut one = vec![0; len];
                Downscaler::new(src_size, dst_size).run(&src, &mut one, format, !translucent);
                let mut downscaler = Downscaler::new(src_size, dst_size);
                for bands in [2, 3, 7, 100] {
                    let mut banded = vec![0; len];
                    downscaler.run_in_bands(&src, &mut banded, format, !translucent, bands);
                    assert!(
                        banded == one,
                        "{src_size} → {dst_size} {format} in {bands} bands"
                    );
                }
            }
        }
    }

    #[test]
    fn opaque_paths_agree_with_the_alpha_paths_on_opaque_images() {
        let mut rng = Rng::new(0x5eed_0203);
        for (src_size, dst_size) in [
            (PixelSize::new(64, 48), PixelSize::new(32, 24)),
            (PixelSize::new(64, 48), PixelSize::new(45, 34)),
        ] {
            let src = image(&mut rng, src_size, false);
            let mut downscaler = Downscaler::new(src_size, dst_size);
            let mut fast = vec![0; usize::try_from(dst_size.area()).unwrap() * 4];
            let mut weighted = fast.clone();
            downscaler.run(&src, &mut fast, PixelFormat::Rgba8, true);
            downscaler.run(&src, &mut weighted, PixelFormat::Rgba8, false);
            assert_eq!(fast, weighted, "{src_size} → {dst_size}");
        }
    }

    #[test]
    fn transparent_pixels_do_not_darken_their_neighbors() {
        // Opaque red beside transparent black: red at half alpha, not dark red.
        let mut downscaler = Downscaler::new(PixelSize::new(2, 2), PixelSize::new(1, 1));
        let src = [255, 0, 0, 255, 0, 0, 0, 0].repeat(2);
        let mut out = [0; 4];
        downscaler.run(&src, &mut out, PixelFormat::Rgba8, false);
        assert_eq!(out, [255, 0, 0, 128]);
        let all_clear = [0_u8; 16];
        downscaler.run(&all_clear, &mut out, PixelFormat::Rgba8, false);
        assert_eq!(out, [0; 4]);
    }

    #[test]
    fn the_same_size_copies() {
        let mut rng = Rng::new(0x5eed_0204);
        let size = PixelSize::new(9, 4);
        let src = image(&mut rng, size, true);
        let mut downscaler = Downscaler::new(size, size);
        let mut out = vec![0; src.len()];
        downscaler.run(&src, &mut out, PixelFormat::Rgba8, false);
        // Fully transparent pixels come out as transparent black.
        let expected: Vec<u8> = src
            .chunks(4)
            .flat_map(|pixel| {
                if pixel[3] == 0 {
                    [0; 4]
                } else {
                    [pixel[0], pixel[1], pixel[2], pixel[3]]
                }
            })
            .collect();
        assert_eq!(out, expected);
    }

    #[test]
    #[should_panic(expected = "cannot downscale 4×4 to 5×4")]
    fn upscaling_is_refused() {
        let _ = Downscaler::new(PixelSize::new(4, 4), PixelSize::new(5, 4));
    }
}
