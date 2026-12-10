//! Fast sRGB-to-Display P3 color conversion for terminals that interpret raw image pixels in
//! Display P3.

use std::fmt;
use std::sync::LazyLock;

use crate::color;

const STEPS: usize = 4096;
const LAST_STEP: u16 = 4095;

/// Sub-step precision in linear light (16× finer than the encode table) so matrix multiplication
/// rounds only once.
const UNITS_PER_STEP: u32 = 16;

const COEFFICIENT_BITS: u32 = 14;

/// Linear sRGB to linear Display P3 matrix in `1/2^14` fixed-point units.
///
/// Derived from sRGB and Display P3 primaries with a shared D65 white point; each row sums to
/// exactly `2^14` so neutral grays map to themselves unchanged.
const MATRIX: [[u32; 3]; 3] = [[13475, 2909, 0], [544, 15840, 0], [280, 1186, 14918]];

/// Fixed-point sRGB to Display P3 converter.
///
/// Used when a terminal interprets Kitty graphics pixels as Display P3 so sRGB colors render
/// accurately instead of oversaturated. Both color spaces share the sRGB transfer function and
/// D65 white point, differing only in primaries.
///
/// Channels decode through a 256-entry linear lookup table, multiply by a fixed-point 3×3
/// matrix, and re-encode via a 4096-entry table. Neutral grays map identically, and all other
/// colors stay within ±1 8-bit step of the exact floating-point transform.
pub struct DisplayP3 {
    /// Linearized 8-bit sRGB values scaled to `0..=65520` (`LAST_STEP * UNITS_PER_STEP`).
    linear: [u16; 256],
    /// Re-encoded 8-bit Display P3 values across `0..STEPS` linear steps.
    encode: [u8; STEPS],
}

impl DisplayP3 {
    /// Returns the shared lazily initialized converter instance.
    #[must_use]
    pub fn get() -> &'static Self {
        static TABLES: LazyLock<DisplayP3> = LazyLock::new(DisplayP3::new);
        &TABLES
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rounded values stay within 0..=65520 and 0..=255"
    )]
    fn new() -> Self {
        let full = f64::from(u32::from(LAST_STEP) * UNITS_PER_STEP);
        let mut linear = [0; 256];
        for (slot, value) in linear.iter_mut().zip(0..=u8::MAX) {
            *slot = (color::linear(value) * full).round() as u16;
        }
        let mut encode = [0; STEPS];
        for (slot, step) in encode.iter_mut().zip(0..=LAST_STEP) {
            *slot = (color::encode(f64::from(step) / f64::from(LAST_STEP)) * 255.0).round() as u8;
        }
        Self { linear, encode }
    }

    /// Converts a single sRGB `[r, g, b]` triple to Display P3.
    #[must_use]
    pub fn convert(&self, rgb: [u8; 3]) -> [u8; 3] {
        let linear = rgb.map(|channel| u32::from(self.linear[usize::from(channel)]));
        let shift = COEFFICIENT_BITS + UNITS_PER_STEP.trailing_zeros();
        MATRIX.map(|row| {
            let sum = row[0] * linear[0] + row[1] * linear[1] + row[2] * linear[2];
            let step = (sum + (1 << (shift - 1))) >> shift;
            self.encode[(step as usize).min(STEPS - 1)]
        })
    }

    /// Converts packed RGB8 pixels from sRGB to Display P3 in place.
    ///
    /// Consecutive identical pixels reuse the previous lookup for fast flat-color fills.
    ///
    /// # Panics
    ///
    /// Panics if `pixels.len()` is not a multiple of 3.
    pub fn convert_rgb(&self, pixels: &mut [u8]) {
        self.convert_pixels::<3>(pixels);
    }

    /// Converts straight-alpha RGBA8 pixels from sRGB to Display P3 in place, preserving alpha.
    ///
    /// Consecutive identical RGB values reuse the previous lookup for fast flat-color fills.
    ///
    /// # Panics
    ///
    /// Panics if `pixels.len()` is not a multiple of 4.
    pub fn convert_rgba(&self, pixels: &mut [u8]) {
        self.convert_pixels::<4>(pixels);
    }

    /// Converts straight-alpha RGBA8 pixels to Display P3 RGB8 (dropping alpha) in a single pass.
    ///
    /// Equivalent to [`super::rgba_to_rgb`] followed by [`Self::convert_rgb`].
    ///
    /// # Panics
    ///
    /// Panics if `rgba` is not a multiple of 4 bytes or `rgb` does not hold the same pixel count.
    pub fn convert_rgba_to_rgb(&self, rgba: &[u8], rgb: &mut [u8]) {
        let (from, rest) = rgba.as_chunks::<4>();
        assert!(rest.is_empty(), "rgba length must be a multiple of 4");
        let (to, rest) = rgb.as_chunks_mut::<3>();
        assert!(
            rest.is_empty() && to.len() == from.len(),
            "rgb length must match pixel count"
        );
        let mut last = None;
        for (from, to) in from.iter().zip(to) {
            *to = self.convert_run([from[0], from[1], from[2]], &mut last);
        }
    }

    fn convert_pixels<const N: usize>(&self, pixels: &mut [u8]) {
        let (pixels, rest) = pixels.as_chunks_mut::<N>();
        assert!(
            rest.is_empty(),
            "pixel buffer length must be a multiple of {N}"
        );
        let mut last = None;
        for pixel in pixels {
            let converted = self.convert_run([pixel[0], pixel[1], pixel[2]], &mut last);
            pixel[..3].copy_from_slice(&converted);
        }
    }

    /// Caches the most recent conversion so runs of solid color skip the matrix multiply.
    fn convert_run(&self, rgb: [u8; 3], last: &mut Option<([u8; 3], [u8; 3])>) -> [u8; 3] {
        match *last {
            Some((from, to)) if from == rgb => to,
            _ => {
                let to = self.convert(rgb);
                *last = Some((rgb, to));
                to
            }
        }
    }
}

impl fmt::Debug for DisplayP3 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DisplayP3")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_rng::Rng;

    type Matrix = [[f64; 3]; 3];

    /// The matrix from linear RGB with primaries `xy` (red, green, blue chromaticities) to
    /// CIE XYZ, with the D65 white point.
    fn to_xyz(xy: [(f64, f64); 3]) -> Matrix {
        let (white_x, white_y) = (0.3127, 0.3290);
        let white = [white_x / white_y, 1.0, (1.0 - white_x - white_y) / white_y];
        let primaries = [
            xy.map(|(x, y)| x / y),
            [1.0; 3],
            xy.map(|(x, y)| (1.0 - x - y) / y),
        ];
        let scale = multiply_vector(&invert(&primaries), white);
        std::array::from_fn(|row| std::array::from_fn(|col| primaries[row][col] * scale[col]))
    }

    #[expect(
        clippy::many_single_char_names,
        reason = "the textbook names of a 3×3 matrix's entries"
    )]
    fn invert(m: &Matrix) -> Matrix {
        let [[a, b, c], [d, e, f], [g, h, i]] = *m;
        let det = a * (e * i - f * h) - b * (d * i - f * g) + c * (d * h - e * g);
        [
            [e * i - f * h, c * h - b * i, b * f - c * e],
            [f * g - d * i, a * i - c * g, c * d - a * f],
            [d * h - e * g, b * g - a * h, a * e - b * d],
        ]
        .map(|row| row.map(|value| value / det))
    }

    fn multiply(a: &Matrix, b: &Matrix) -> Matrix {
        std::array::from_fn(|row| {
            std::array::from_fn(|col| (0..3).map(|k| a[row][k] * b[k][col]).sum())
        })
    }

    fn multiply_vector(m: &Matrix, v: [f64; 3]) -> [f64; 3] {
        std::array::from_fn(|row| (0..3).map(|k| m[row][k] * v[k]).sum())
    }

    /// The exact matrix from linear sRGB to linear Display P3.
    fn exact_matrix() -> Matrix {
        let srgb = to_xyz([(0.64, 0.33), (0.30, 0.60), (0.15, 0.06)]);
        let p3 = to_xyz([(0.680, 0.320), (0.265, 0.690), (0.150, 0.060)]);
        multiply(&invert(&p3), &srgb)
    }

    /// The exact Display P3 color of `rgb`, in 8-bit units, unrounded.
    fn exact(rgb: [u8; 3]) -> [f64; 3] {
        let linear = rgb.map(color::linear);
        multiply_vector(&exact_matrix(), linear)
            .map(|value| color::encode(value.clamp(0.0, 1.0)) * 255.0)
    }

    #[test]
    fn the_matrix_is_the_exact_one_rounded() {
        let scale = f64::from(1 << COEFFICIENT_BITS);
        for (exact, fixed) in exact_matrix().iter().zip(MATRIX) {
            assert_eq!(
                fixed.iter().sum::<u32>(),
                1 << COEFFICIENT_BITS,
                "{fixed:?}"
            );
            for (exact, fixed) in exact.iter().zip(fixed) {
                // Rounding, and the remainder of a row's rounding on its largest coefficient.
                assert!(
                    (exact * scale - f64::from(fixed)).abs() <= 1.0,
                    "{exact} {fixed}"
                );
            }
        }
    }

    #[test]
    fn grays_stay_gray() {
        let p3 = DisplayP3::get();
        for value in 0..=255 {
            assert_eq!(p3.convert([value; 3]), [value; 3]);
        }
    }

    #[test]
    fn colors_are_within_a_step_of_the_exact_conversion() {
        let p3 = DisplayP3::get();
        let mut rng = Rng::new(0x9e37_79b9);
        let corners = [0, 1, 2, 127, 128, 254, 255];
        let mut colors: Vec<[u8; 3]> = corners
            .iter()
            .flat_map(|&r| {
                corners
                    .iter()
                    .flat_map(move |&g| corners.map(|b| [r, g, b]))
            })
            .collect();
        colors.extend((0..50_000).map(|_| [rng.byte(), rng.byte(), rng.byte()]));
        for rgb in colors {
            let converted = p3.convert(rgb);
            for (fixed, exact) in converted.iter().zip(exact(rgb)) {
                assert!(
                    (f64::from(*fixed) - exact).abs() < 1.0,
                    "{rgb:?}: {converted:?}"
                );
            }
        }
        // The primaries move inward, as Display P3's are further out.
        assert_eq!(p3.convert([255, 0, 0]), [234, 51, 35]);
        assert_eq!(p3.convert([0, 255, 0]), [117, 251, 76]);
        assert_eq!(p3.convert([0, 0, 255]), [0, 0, 245]);
    }

    #[test]
    fn rgba_pixels_keep_their_alpha() {
        let p3 = DisplayP3::get();
        let mut rng = Rng::new(7);
        let mut pixels = vec![0; 4 * 64];
        rng.fill(&mut pixels);
        // Runs of one color, as in flat areas.
        pixels.copy_within(0..4, 4);
        pixels.copy_within(0..8, 8);
        let original = pixels.clone();
        p3.convert_rgba(&mut pixels);
        for (before, after) in original
            .as_chunks::<4>()
            .0
            .iter()
            .zip(pixels.as_chunks::<4>().0)
        {
            assert_eq!(after[..3], p3.convert([before[0], before[1], before[2]]));
            assert_eq!(after[3], before[3]);
        }
    }

    #[test]
    fn rgb_pixels_convert_as_rgba_ones_do() {
        let p3 = DisplayP3::get();
        let mut rng = Rng::new(11);
        let mut rgb = vec![0; 3 * 64];
        rng.fill(&mut rgb);
        // Runs of one color, as in flat areas.
        rgb.copy_within(0..3, 3);
        rgb.copy_within(0..6, 6);
        let mut rgba: Vec<u8> = rgb
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|&[r, g, b]| [r, g, b, 0xff])
            .collect();
        p3.convert_rgb(&mut rgb);
        p3.convert_rgba(&mut rgba);
        for (rgb, rgba) in rgb.as_chunks::<3>().0.iter().zip(rgba.as_chunks::<4>().0) {
            assert_eq!(rgb[..], rgba[..3]);
        }
    }

    #[test]
    fn rgba_converts_to_rgb_in_one_pass_as_in_two() {
        let p3 = DisplayP3::get();
        let rgba: Vec<u8> = [
            [10, 20, 30, 255],
            [10, 20, 30, 128],
            [200, 40, 90, 255],
            [0, 0, 0, 0],
        ]
        .concat();
        let mut two = vec![0; 12];
        crate::kernel::rgba_to_rgb(&rgba, &mut two);
        p3.convert_rgb(&mut two);
        let mut one = vec![0; 12];
        p3.convert_rgba_to_rgb(&rgba, &mut one);
        assert_eq!(one, two);
    }
}
