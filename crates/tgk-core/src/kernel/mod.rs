//! High-throughput pixel kernels for format conversion, damage comparison, color management,
//! and downscaling.
//!
//! All kernels are written in safe Rust using fixed-width chunked loops so LLVM can
//! auto-vectorize them cleanly. Simple scalar equivalents live in [`mod@reference`] to serve as
//! executable specifications and test oracles. Run `cargo bench -p tgk-core` to benchmark them.
//!
//! Input and output slices must be tightly packed pixel runs (one row, or contiguous rows with
//! no stride padding).

mod downscale;
mod p3;

pub use self::downscale::{Downscaler, shrink, shrunk};
pub use self::p3::DisplayP3;
use crate::pixel::{AlphaMode, PixelFormat};

/// Chunk width (in pixels) processed per vectorized loop iteration.
const LANES: usize = 16;

/// Converts premultiplied BGRA8 pixels to straight-alpha RGBA8, returning `true` if every pixel
/// is fully opaque (`alpha == 255`).
///
/// Opaque chunks take a fast swizzle-only path. Translucent pixels are unpremultiplied by
/// dividing by alpha (rounded to nearest and clamped to `255`); fully transparent pixels become
/// `[0, 0, 0, 0]`.
///
/// # Panics
///
/// Panics if `src` is not a multiple of 4 bytes or `dst.len() != src.len()`.
pub fn premultiplied_bgra_to_rgba(src: &[u8], dst: &mut [u8]) -> bool {
    four_channels_to_rgba(src, PixelFormat::Bgra8, AlphaMode::Premultiplied, dst)
}

/// Converts packed pixels of `format` and `alpha` into straight-alpha RGBA8, returning `true`
/// if every pixel is fully opaque.
///
/// Premultiplied inputs are unpremultiplied as in [`premultiplied_bgra_to_rgba`]; straight
/// inputs are copied or channel-swizzled; RGB8 inputs are expanded with `alpha = 255`.
///
/// # Panics
///
/// Panics if `src` does not contain a whole number of pixels in `format`, or if `dst` cannot
/// hold the exact same number of RGBA8 pixels.
pub fn to_straight_rgba(src: &[u8], format: PixelFormat, alpha: AlphaMode, dst: &mut [u8]) -> bool {
    match format {
        PixelFormat::Bgra8 | PixelFormat::Rgba8 => four_channels_to_rgba(src, format, alpha, dst),
        PixelFormat::Rgb8 => {
            rgb_to_rgba(src, dst);
            true
        }
    }
}

fn four_channels_to_rgba(
    src: &[u8],
    format: PixelFormat,
    alpha: AlphaMode,
    dst: &mut [u8],
) -> bool {
    assert_pixels(src, 4, dst, 4);
    let swap = format == PixelFormat::Bgra8;
    let premultiplied = alpha == AlphaMode::Premultiplied;
    let (src_chunks, src_rest) = src.as_chunks::<{ 4 * LANES }>();
    let (dst_chunks, dst_rest) = dst.as_chunks_mut::<{ 4 * LANES }>();
    let mut opaque = true;
    for (src, dst) in src_chunks.iter().zip(dst_chunks) {
        let (src_pixels, _) = src.as_chunks::<4>();
        let all_opaque = src_pixels.iter().fold(0xff, |all, pixel| all & pixel[3]) == 0xff;
        if all_opaque || !premultiplied {
            let (dst_pixels, _) = dst.as_chunks_mut::<4>();
            if swap {
                for (src, dst) in src_pixels.iter().zip(dst_pixels) {
                    *dst = swizzle(*src);
                }
            } else {
                dst.copy_from_slice(src);
            }
            opaque &= all_opaque;
        } else {
            opaque = false;
            reference::to_straight_rgba(src, format, alpha, dst);
        }
    }
    let rest_opaque = reference::to_straight_rgba(src_rest, format, alpha, dst_rest);
    opaque && rest_opaque
}

/// Expands packed RGB8 pixels to opaque RGBA8 (`alpha = 255`).
///
/// # Panics
///
/// Panics if `src` is not a multiple of 3 bytes or `dst` does not hold the same pixel count.
pub fn rgb_to_rgba(src: &[u8], dst: &mut [u8]) {
    assert_pixels(src, 3, dst, 4);
    let (src_chunks, src_rest) = src.as_chunks::<{ 3 * LANES }>();
    let (dst_chunks, dst_rest) = dst.as_chunks_mut::<{ 4 * LANES }>();
    let expand = |src: &[u8], dst: &mut [u8]| {
        let (src_pixels, _) = src.as_chunks::<3>();
        let (dst_pixels, _) = dst.as_chunks_mut::<4>();
        for (&[red, green, blue], dst) in src_pixels.iter().zip(dst_pixels) {
            *dst = [red, green, blue, 0xff];
        }
    };
    for (src, dst) in src_chunks.iter().zip(dst_chunks) {
        expand(src, dst);
    }
    expand(src_rest, dst_rest);
}

/// Swaps the red and blue bytes of a 4-byte pixel (`BGRA <-> RGBA`).
fn swizzle(pixel: [u8; 4]) -> [u8; 4] {
    let value = u32::from_le_bytes(pixel);
    ((value & 0xff00_ff00) | ((value >> 16) & 0xff) | ((value & 0xff) << 16)).to_le_bytes()
}

/// Converts BGRA8 pixels to RGB8 by swizzling and dropping alpha.
///
/// Intended for opaque images; RGB channels of translucent pixels are copied verbatim.
///
/// # Panics
///
/// Panics if `src` is not a multiple of 4 bytes or `dst` does not hold the same pixel count.
pub fn bgra_to_rgb(src: &[u8], dst: &mut [u8]) {
    drop_alpha(src, dst, |[blue, green, red, _]| [red, green, blue]);
}

/// Converts RGBA8 pixels to RGB8 by dropping alpha.
///
/// # Panics
///
/// Panics if `src` is not a multiple of 4 bytes or `dst` does not hold the same pixel count.
pub fn rgba_to_rgb(src: &[u8], dst: &mut [u8]) {
    drop_alpha(src, dst, |[red, green, blue, _]| [red, green, blue]);
}

fn drop_alpha(src: &[u8], dst: &mut [u8], convert: impl Fn([u8; 4]) -> [u8; 3]) {
    assert_pixels(src, 4, dst, 3);
    let (src_chunks, src_rest) = src.as_chunks::<{ 4 * LANES }>();
    let (dst_chunks, dst_rest) = dst.as_chunks_mut::<{ 3 * LANES }>();
    for (src, dst) in src_chunks.iter().zip(dst_chunks) {
        let (src_pixels, _) = src.as_chunks::<4>();
        let (dst_pixels, _) = dst.as_chunks_mut::<3>();
        for (src, dst) in src_pixels.iter().zip(dst_pixels) {
            *dst = convert(*src);
        }
    }
    let (src_pixels, _) = src_rest.as_chunks::<4>();
    let (dst_pixels, _) = dst_rest.as_chunks_mut::<3>();
    for (src, dst) in src_pixels.iter().zip(dst_pixels) {
        *dst = convert(*src);
    }
}

/// Recovers straight-alpha RGBA8 pixels from two opaque BGRA8 renderings of the same scene:
/// one composited over black and one over white.
///
/// Returns `true` if every recovered pixel is opaque. A pixel with color `c` and alpha `a`
/// yields `a*c` over black and `a*c + (1 - a)*255` over white, so `(white - black)` gives
/// `1 - a` (averaged across RGB channels to reduce rounding error), and dividing `black` by `a`
/// recovers `c`. If the white rendering is darker than the black one, the pixel is treated as
/// opaque.
///
/// # Panics
///
/// Panics if `black`, `white`, and `dst` are not equal-length multiples of 4 bytes.
pub fn recover_alpha(black: &[u8], white: &[u8], dst: &mut [u8]) -> bool {
    assert_pixels(black, 4, dst, 4);
    assert_eq!(
        black.len(),
        white.len(),
        "black and white buffers must have the same length"
    );
    let mut opaque = true;
    let pixels = black
        .as_chunks::<4>()
        .0
        .iter()
        .zip(white.as_chunks::<4>().0)
        .zip(dst.as_chunks_mut::<4>().0);
    for ((&[blue, green, red, _], &[white_blue, white_green, white_red, _]), out) in pixels {
        let difference = u32::from(white_blue.saturating_sub(blue))
            + u32::from(white_green.saturating_sub(green))
            + u32::from(white_red.saturating_sub(red));
        let alpha = 255 - u8::try_from((difference + 1) / 3).unwrap_or(u8::MAX);
        let unpremultiply =
            |channel: u8| reference::UNPREMULTIPLY[usize::from(alpha)][usize::from(channel)];
        *out = [
            unpremultiply(red),
            unpremultiply(green),
            unpremultiply(blue),
            alpha,
        ];
        opaque &= alpha == 255;
    }
    opaque
}

/// Compares `a` and `b` in `block_len`-byte chunks, writing a bitmask of differing blocks into
/// `changed` and returning the count of differing blocks.
///
/// Bit `k % 64` of `changed[k / 64]` is set iff block `k` differs (the trailing block may be
/// shorter than `block_len`). Words covering the block range are overwritten with unused tail
/// bits cleared; words beyond the block range are untouched.
///
/// # Panics
///
/// Panics if `a.len() != b.len()`, `block_len == 0`, or `changed` has fewer than one bit per
/// block.
pub fn changed_blocks(a: &[u8], b: &[u8], block_len: usize, changed: &mut [u64]) -> usize {
    let blocks = check_blocks(a, b, block_len, changed);
    changed[..blocks.div_ceil(64)].fill(0);
    let mut count = 0;
    for (index, (a, b)) in a.chunks(block_len).zip(b.chunks(block_len)).enumerate() {
        if a != b {
            changed[index / 64] |= 1 << (index % 64);
            count += 1;
        }
    }
    count
}

fn check_blocks(a: &[u8], b: &[u8], block_len: usize, changed: &[u64]) -> usize {
    assert_eq!(a.len(), b.len(), "compared buffers differ in length");
    assert!(block_len > 0, "block length must be non-zero");
    let blocks = a.len().div_ceil(block_len);
    assert!(
        changed.len() * 64 >= blocks,
        "{blocks} blocks need {} words of bits, got {}",
        blocks.div_ceil(64),
        changed.len()
    );
    blocks
}

fn assert_pixels(src: &[u8], src_bpp: usize, dst: &[u8], dst_bpp: usize) {
    assert!(
        src.len().is_multiple_of(src_bpp),
        "source length {} is not a whole number of {src_bpp}-byte pixels",
        src.len()
    );
    assert_eq!(
        dst.len(),
        src.len() / src_bpp * dst_bpp,
        "destination holds a different number of pixels than the source"
    );
}

/// Scalar reference implementations of the pixel kernels.
///
/// These define the exact output semantics and serve as test oracles for the vectorized
/// implementations.
pub mod reference {
    use super::{assert_pixels, check_blocks};
    use crate::geometry::PixelSize;
    use crate::pixel::{AlphaMode, PixelFormat};

    /// Lookup table `UNPREMULTIPLY[alpha][color] = round(color * 255 / alpha).min(255)`.
    /// Row 0 is all zeros.
    pub(super) static UNPREMULTIPLY: [[u8; 256]; 256] = unpremultiply_table();

    #[expect(
        clippy::large_stack_arrays,
        reason = "evaluated at compile time as a static initializer"
    )]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "values are clamped to 255 before casting; u8::try_from is not const"
    )]
    const fn unpremultiply_table() -> [[u8; 256]; 256] {
        let mut table = [[0; 256]; 256];
        let mut alpha = 1;
        while alpha < 256 {
            let mut color = 0;
            while color < 256 {
                let straight = (color * 255 + alpha / 2) / alpha;
                table[alpha][color] = if straight > 255 { 255 } else { straight as u8 };
                color += 1;
            }
            alpha += 1;
        }
        table
    }

    /// Scalar reference for [`super::premultiplied_bgra_to_rgba`].
    ///
    /// # Panics
    ///
    /// Same conditions as [`super::premultiplied_bgra_to_rgba`].
    pub fn premultiplied_bgra_to_rgba(src: &[u8], dst: &mut [u8]) -> bool {
        to_straight_rgba(src, PixelFormat::Bgra8, AlphaMode::Premultiplied, dst)
    }

    /// Scalar reference for [`super::to_straight_rgba`].
    ///
    /// # Panics
    ///
    /// Same conditions as [`super::to_straight_rgba`].
    pub fn to_straight_rgba(
        src: &[u8],
        format: PixelFormat,
        alpha: AlphaMode,
        dst: &mut [u8],
    ) -> bool {
        if format == PixelFormat::Rgb8 {
            assert_pixels(src, 3, dst, 4);
            for (src, dst) in src.chunks(3).zip(dst.chunks_mut(4)) {
                dst.copy_from_slice(&[src[0], src[1], src[2], 255]);
            }
            return true;
        }
        assert_pixels(src, 4, dst, 4);
        let premultiplied = alpha == AlphaMode::Premultiplied;
        let mut opaque = true;
        let (src_pixels, _) = src.as_chunks::<4>();
        let (dst_pixels, _) = dst.as_chunks_mut::<4>();
        for (&[first, green, third, alpha], dst) in src_pixels.iter().zip(dst_pixels) {
            let (red, blue) = if format == PixelFormat::Bgra8 {
                (third, first)
            } else {
                (first, third)
            };
            *dst = if alpha == 255 || !premultiplied {
                [red, green, blue, alpha]
            } else {
                let straight = &UNPREMULTIPLY[usize::from(alpha)];
                [
                    straight[usize::from(red)],
                    straight[usize::from(green)],
                    straight[usize::from(blue)],
                    alpha,
                ]
            };
            opaque &= alpha == 255;
        }
        opaque
    }

    /// Scalar reference for [`super::bgra_to_rgb`].
    ///
    /// # Panics
    ///
    /// Same conditions as [`super::bgra_to_rgb`].
    pub fn bgra_to_rgb(src: &[u8], dst: &mut [u8]) {
        assert_pixels(src, 4, dst, 3);
        for (src, dst) in src.chunks(4).zip(dst.chunks_mut(3)) {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
        }
    }

    /// Scalar reference for [`super::rgba_to_rgb`].
    ///
    /// # Panics
    ///
    /// Same conditions as [`super::rgba_to_rgb`].
    pub fn rgba_to_rgb(src: &[u8], dst: &mut [u8]) {
        assert_pixels(src, 4, dst, 3);
        for (src, dst) in src.chunks(4).zip(dst.chunks_mut(3)) {
            dst[0] = src[0];
            dst[1] = src[1];
            dst[2] = src[2];
        }
    }

    /// Floating-point area-averaging reference for [`super::Downscaler`].
    ///
    /// Returns tightly packed pixels in `format`.
    ///
    /// # Panics
    ///
    /// Panics if `src` does not match `src_size` RGBA8 pixels, or if `dst_size` is empty or
    /// larger than `src_size`.
    #[must_use]
    pub fn downscale(
        src: &[u8],
        src_size: PixelSize,
        dst_size: PixelSize,
        format: PixelFormat,
    ) -> Vec<u8> {
        assert_eq!(src.len() as u64, src_size.area() * 4);
        assert!(
            !dst_size.is_empty()
                && dst_size.width <= src_size.width
                && dst_size.height <= src_size.height
        );
        let (src_width, src_height) = (src_size.width as usize, src_size.height as usize);
        let (dst_width, dst_height) = (dst_size.width as usize, dst_size.height as usize);
        // Scale coordinates so each source pixel has length `dst` and each output pixel has length
        // `src`, keeping all overlap boundaries exact integers.
        let overlap = |pixel: usize, out: usize, src: usize, dst: usize| {
            let (start, end) = (out * src, (out + 1) * src);
            let length = end
                .min((pixel + 1) * dst)
                .saturating_sub(start.max(pixel * dst));
            f64::from(u32::try_from(length).expect("images of at most 10000 pixels a side"))
        };
        let mut out = Vec::with_capacity(dst_width * dst_height * format.bytes_per_pixel());
        for row in 0..dst_height {
            for column in 0..dst_width {
                let (mut weight, mut alpha, mut color) = (0.0, 0.0, [0.0; 3]);
                for y in
                    row * src_height / dst_height..((row + 1) * src_height).div_ceil(dst_height)
                {
                    let vertical = overlap(y, row, src_height, dst_height);
                    for x in column * src_width / dst_width
                        ..((column + 1) * src_width).div_ceil(dst_width)
                    {
                        let w = vertical * overlap(x, column, src_width, dst_width);
                        let pixel = &src[(y * src_width + x) * 4..][..4];
                        let a = f64::from(pixel[3]);
                        weight += w;
                        alpha += w * a;
                        for (sum, &value) in color.iter_mut().zip(pixel) {
                            *sum += w * a * f64::from(value);
                        }
                    }
                }
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "rounded averages of u8 values stay in 0..=255"
                )]
                let byte = |value: f64| value.round() as u8;
                let [red, green, blue] = if alpha > 0.0 {
                    color.map(|sum| byte(sum / alpha))
                } else {
                    [0; 3]
                };
                let a = byte(alpha / weight);
                match format {
                    PixelFormat::Rgba8 => out.extend_from_slice(&[red, green, blue, a]),
                    PixelFormat::Rgb8 => out.extend_from_slice(&[red, green, blue]),
                    PixelFormat::Bgra8 => out.extend_from_slice(&[blue, green, red, a]),
                }
            }
        }
        out
    }

    /// Scalar reference for [`super::changed_blocks`].
    ///
    /// # Panics
    ///
    /// Same conditions as [`super::changed_blocks`].
    pub fn changed_blocks(a: &[u8], b: &[u8], block_len: usize, changed: &mut [u64]) -> usize {
        let blocks = check_blocks(a, b, block_len, changed);
        for word in &mut changed[..blocks.div_ceil(64)] {
            *word = 0;
        }
        let mut count = 0;
        for block in 0..blocks {
            let start = block * block_len;
            let end = (start + block_len).min(a.len());
            if (start..end).any(|i| a[i] != b[i]) {
                changed[block / 64] |= 1 << (block % 64);
                count += 1;
            }
        }
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_rng::Rng;

    /// Premultiplied BGRA pixels: mostly opaque, some translucent, some transparent, and a few
    /// invalid ones whose color exceeds alpha.
    fn premultiplied_pixels(rng: &mut Rng, count: usize, translucent_percent: u32) -> Vec<u8> {
        let mut pixels = vec![0; count * 4];
        rng.fill(&mut pixels);
        for pixel in pixels.as_chunks_mut::<4>().0 {
            let alpha = if rng.below(100) < translucent_percent {
                [0, 1, 2, 127, 128, 254, rng.byte()][rng.index(7)]
            } else {
                255
            };
            pixel[3] = alpha;
            // Valid premultiplied color is at most alpha; leave a few pixels invalid.
            if rng.below(50) != 0 {
                for channel in &mut pixel[..3] {
                    *channel = (*channel).min(alpha);
                }
            }
        }
        pixels
    }

    #[test]
    fn unpremultiply_rounds_to_nearest() {
        let mut dst = [0; 4];
        // 50 % gray at half alpha is mid gray; 1/255 alpha scales color by 255.
        assert!(!premultiplied_bgra_to_rgba(&[64, 64, 64, 128], &mut dst));
        assert_eq!(dst, [128, 128, 128, 128]);
        assert!(!premultiplied_bgra_to_rgba(&[1, 0, 0, 1], &mut dst));
        assert_eq!(dst, [0, 0, 255, 1]);
        // Invalid color above alpha clamps; transparent pixels become transparent black.
        assert!(!premultiplied_bgra_to_rgba(&[200, 9, 9, 100], &mut dst));
        assert_eq!(dst, [23, 23, 255, 100]);
        assert!(!premultiplied_bgra_to_rgba(&[7, 8, 9, 0], &mut dst));
        assert_eq!(dst, [0, 0, 0, 0]);
        assert!(premultiplied_bgra_to_rgba(&[1, 2, 3, 255], &mut dst));
        assert_eq!(dst, [3, 2, 1, 255]);
    }

    #[test]
    fn unpremultiply_table_matches_the_formula_everywhere() {
        let mut dst = [0; 4];
        for alpha in 1..=255_u8 {
            for color in 0..=255_u8 {
                let pixel = [color, 0, 0, alpha];
                reference::premultiplied_bgra_to_rgba(&pixel, &mut dst);
                let (color, alpha) = (u32::from(color), u32::from(alpha));
                let expected = ((color * 255 + alpha / 2) / alpha).min(255);
                assert_eq!(u32::from(dst[2]), expected, "color {color}, alpha {alpha}");
            }
        }
    }

    #[test]
    fn conversions_match_the_reference() {
        let mut rng = Rng::new(0x5eed_0101);
        for round in 0..400 {
            // Lengths around and between chunk boundaries, with and without translucency.
            let count = rng.index(5 * LANES);
            let translucent = [0, 0, 1, 30][round % 4];
            let src = premultiplied_pixels(&mut rng, count, translucent);

            let (mut fast, mut slow) = (vec![0; count * 4], vec![0; count * 4]);
            let opaque = premultiplied_bgra_to_rgba(&src, &mut fast);
            assert_eq!(
                opaque,
                reference::premultiplied_bgra_to_rgba(&src, &mut slow)
            );
            assert_eq!(fast, slow);
            let (src_pixels, _) = src.as_chunks::<4>();
            assert_eq!(opaque, src_pixels.iter().all(|pixel| pixel[3] == 255));

            let (mut fast, mut slow) = (vec![0; count * 3], vec![0; count * 3]);
            bgra_to_rgb(&src, &mut fast);
            reference::bgra_to_rgb(&src, &mut slow);
            assert_eq!(fast, slow);

            rgba_to_rgb(&src, &mut fast);
            reference::rgba_to_rgb(&src, &mut slow);
            assert_eq!(fast, slow);
        }
    }

    #[test]
    fn every_format_converts_to_straight_rgba() {
        let mut rng = Rng::new(0x5eed_0103);
        for round in 0..300 {
            let count = rng.index(5 * LANES);
            let src = premultiplied_pixels(&mut rng, count, [0, 1, 30][round % 3]);
            for (format, alpha) in [
                (PixelFormat::Bgra8, AlphaMode::Premultiplied),
                (PixelFormat::Bgra8, AlphaMode::Straight),
                (PixelFormat::Rgba8, AlphaMode::Premultiplied),
                (PixelFormat::Rgba8, AlphaMode::Straight),
            ] {
                let (mut fast, mut slow) = (vec![0; count * 4], vec![0; count * 4]);
                let opaque = to_straight_rgba(&src, format, alpha, &mut fast);
                assert_eq!(
                    opaque,
                    reference::to_straight_rgba(&src, format, alpha, &mut slow)
                );
                assert_eq!(fast, slow, "{format} {alpha}");
            }
            let rgb = &src[..count / 4 * 3];
            let (mut fast, mut slow) = (vec![0; count / 4 * 4], vec![0; count / 4 * 4]);
            assert!(to_straight_rgba(
                rgb,
                PixelFormat::Rgb8,
                AlphaMode::Straight,
                &mut fast
            ));
            assert!(reference::to_straight_rgba(
                rgb,
                PixelFormat::Rgb8,
                AlphaMode::Premultiplied,
                &mut slow
            ));
            assert_eq!(fast, slow);
        }
    }

    #[test]
    fn straight_and_premultiplied_rgba_differ_only_when_translucent() {
        let mut dst = [0; 8];
        let src = [100, 50, 25, 255, 64, 32, 16, 128];
        assert!(!to_straight_rgba(
            &src,
            PixelFormat::Rgba8,
            AlphaMode::Straight,
            &mut dst
        ));
        assert_eq!(dst, src);
        to_straight_rgba(&src, PixelFormat::Rgba8, AlphaMode::Premultiplied, &mut dst);
        assert_eq!(dst, [100, 50, 25, 255, 128, 64, 32, 128]);
        to_straight_rgba(&src, PixelFormat::Bgra8, AlphaMode::Straight, &mut dst);
        assert_eq!(dst, [25, 50, 100, 255, 16, 32, 64, 128]);
        let mut rgba = [0; 8];
        rgb_to_rgba(&[1, 2, 3, 4, 5, 6], &mut rgba);
        assert_eq!(rgba, [1, 2, 3, 255, 4, 5, 6, 255]);
    }

    #[test]
    fn rgb_conversions_reorder_channels() {
        let mut dst = [0; 6];
        bgra_to_rgb(&[1, 2, 3, 255, 4, 5, 6, 0], &mut dst);
        assert_eq!(dst, [3, 2, 1, 6, 5, 4]);
        rgba_to_rgb(&[1, 2, 3, 255, 4, 5, 6, 0], &mut dst);
        assert_eq!(dst, [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn changed_blocks_matches_the_reference() {
        let mut rng = Rng::new(0x5eed_0102);
        for _ in 0..400 {
            let len = rng.index(3000);
            let mut a = vec![0; len];
            rng.fill(&mut a);
            let mut b = a.clone();
            for _ in 0..rng.below(6) {
                if len > 0 {
                    let at = rng.index(len);
                    b[at] ^= rng.byte().max(1);
                }
            }
            let block_len = 1 + rng.index(300);
            let words = len.div_ceil(block_len).div_ceil(64);
            // Stale bits must be cleared.
            let mut fast = vec![u64::MAX; words];
            let mut slow = vec![u64::MAX; words];
            let count = changed_blocks(&a, &b, block_len, &mut fast);
            assert_eq!(
                count,
                reference::changed_blocks(&a, &b, block_len, &mut slow)
            );
            assert_eq!(fast, slow);
            let set: u32 = fast.iter().map(|word| word.count_ones()).sum();
            assert_eq!(set as usize, count);
        }
    }

    #[test]
    fn changed_blocks_marks_the_right_blocks() {
        let a = [0_u8; 10];
        let mut b = a;
        b[4] = 1;
        b[9] = 1;
        let mut changed = [0];
        assert_eq!(changed_blocks(&a, &b, 4, &mut changed), 2);
        assert_eq!(changed, [0b110]);
        assert_eq!(changed_blocks(&a, &a, 4, &mut changed), 0);
        assert_eq!(changed, [0]);
        // A second word is used from block 64 on.
        let long_a = [0_u8; 65];
        let mut long_b = long_a;
        long_b[64] = 1;
        let mut words = [0, 0];
        assert_eq!(changed_blocks(&long_a, &long_b, 1, &mut words), 1);
        assert_eq!(words, [0, 1]);
    }

    #[test]
    #[should_panic(expected = "not a whole number of 4-byte pixels")]
    fn partial_pixels_are_rejected() {
        premultiplied_bgra_to_rgba(&[0; 5], &mut [0; 4]);
    }

    #[test]
    #[should_panic(expected = "different number of pixels")]
    fn mismatched_destinations_are_rejected() {
        bgra_to_rgb(&[0; 8], &mut [0; 3]);
    }

    #[test]
    #[should_panic(expected = "words of bits")]
    fn short_masks_are_rejected() {
        changed_blocks(&[0; 65], &[0; 65], 1, &mut [0]);
    }

    #[test]
    fn alpha_is_recovered_from_renderings_over_black_and_white() {
        let mut rng = Rng::new(31);
        let mut checked = 0;
        for _ in 0..20_000 {
            let color = [rng.byte(), rng.byte(), rng.byte()];
            let alpha = rng.byte();
            // Composite as a renderer does, rounding to nearest.
            let over = |base: u32| {
                color.map(|channel| {
                    let channel =
                        u32::from(channel) * u32::from(alpha) + base * (255 - u32::from(alpha));
                    u8::try_from((channel + 127) / 255).unwrap()
                })
            };
            let [red, green, blue] = over(0);
            let [white_red, white_green, white_blue] = over(255);
            let mut out = [0; 4];
            let opaque = recover_alpha(
                &[blue, green, red, 255],
                &[white_blue, white_green, white_red, 255],
                &mut out,
            );
            assert!(out[3].abs_diff(alpha) <= 1, "{color:?} at {alpha}: {out:?}");
            assert_eq!(opaque, out[3] == 255);
            // Color is only meaningful where enough of it shows.
            if alpha >= 32 {
                for (channel, recovered) in color.iter().zip(out) {
                    let tolerance = 255 / u32::from(alpha) + 1;
                    assert!(
                        u32::from(channel.abs_diff(recovered)) <= tolerance,
                        "{color:?} at {alpha}: {out:?}"
                    );
                }
                checked += 1;
            }
        }
        assert!(checked > 10_000);
        let mut out = [9; 8];
        // Fully transparent, then a white rendering darker than the black one.
        assert!(!recover_alpha(
            &[0, 0, 0, 255, 200, 200, 200, 255],
            &[255, 255, 255, 255, 100, 100, 100, 255],
            &mut out
        ));
        assert_eq!(out, [0, 0, 0, 0, 200, 200, 200, 255]);
    }
}
