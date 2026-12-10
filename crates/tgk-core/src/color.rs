//! Colors and color schemes.

use std::fmt;

/// An 8-bit sRGB color with straight (non-premultiplied) alpha.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Rgba8 {
    /// Red channel.
    pub r: u8,
    /// Green channel.
    pub g: u8,
    /// Blue channel.
    pub b: u8,
    /// Alpha channel (`0` is fully transparent, `255` is fully opaque).
    pub a: u8,
}

impl Rgba8 {
    /// Opaque black (`#000000`).
    pub const BLACK: Self = Self::opaque(0, 0, 0);
    /// Opaque white (`#ffffff`).
    pub const WHITE: Self = Self::opaque(255, 255, 255);
    /// Fully transparent black (`#00000000`).
    pub const TRANSPARENT: Self = Self::new(0, 0, 0, 0);

    /// Creates a color with the given RGBA channels.
    #[must_use]
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Creates an opaque color (`a = 255`) with the given RGB channels.
    #[must_use]
    pub const fn opaque(r: u8, g: u8, b: u8) -> Self {
        Self::new(r, g, b, 255)
    }

    /// Returns `true` if the color is fully opaque (`a == 255`).
    #[must_use]
    pub const fn is_opaque(self) -> bool {
        self.a == 255
    }

    /// Computes the WCAG 2 relative luminance of the RGB channels in `0.0..=1.0`
    /// (`0.0` is black, `1.0` is white). Alpha is ignored.
    #[must_use]
    pub fn relative_luminance(self) -> f64 {
        let [red, green, blue] = self.to_linear();
        0.2126 * red + 0.7152 * green + 0.0722 * blue
    }

    /// Converts the sRGB red, green, and blue channels to linear light in `0.0..=1.0`.
    /// Alpha is ignored.
    #[must_use]
    pub fn to_linear(self) -> [f64; 3] {
        [self.r, self.g, self.b].map(linear)
    }

    /// Encodes linear-light RGB values (clamped to `0.0..=1.0`) as an opaque sRGB color.
    #[must_use]
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rounded values within 0..=255"
    )]
    pub fn from_linear(rgb: [f64; 3]) -> Self {
        let [r, g, b] = rgb.map(|value| (encode(value.clamp(0.0, 1.0)) * 255.0).round() as u8);
        Self::opaque(r, g, b)
    }
}

/// Converts a single 8-bit sRGB channel to linear light in `0.0..=1.0`.
pub(crate) fn linear(channel: u8) -> f64 {
    let value = f64::from(channel) / 255.0;
    if value <= 0.040_45 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

/// Encodes a linear-light value in `0.0..=1.0` using the sRGB / Display P3 transfer function.
pub(crate) fn encode(linear: f64) -> f64 {
    if linear <= 0.003_130_8 {
        linear * 12.92
    } else {
        1.055 * linear.powf(1.0 / 2.4) - 0.055
    }
}

impl fmt::Display for Rgba8 {
    /// Formats opaque colors as `#rrggbb` and translucent colors as `#rrggbbaa`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}", self.r, self.g, self.b)?;
        if !self.is_opaque() {
            write!(f, "{:02x}", self.a)?;
        }
        Ok(())
    }
}

/// Preferred UI color scheme (mirrors CSS `prefers-color-scheme`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorScheme {
    /// Light text on a dark background.
    Dark,
    /// Dark text on a light background.
    Light,
}

impl ColorScheme {
    /// Picks a matching color scheme for `background` based on perceptual lightness.
    ///
    /// Returns [`ColorScheme::Light`] when CIE L* > 50 (relative luminance above ~0.184),
    /// and [`ColorScheme::Dark`] otherwise.
    #[must_use]
    pub fn for_background(background: Rgba8) -> Self {
        // CIE L* = 50 corresponds to a relative luminance of ((50 + 16) / 116)^3.
        const MIDPOINT: f64 = 0.184_186;
        if background.relative_luminance() > MIDPOINT {
            Self::Light
        } else {
            Self::Dark
        }
    }
}

impl fmt::Display for ColorScheme {
    /// Formats as `"dark"` or `"light"`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Dark => "dark",
            Self::Light => "light",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_as_hex() {
        assert_eq!(Rgba8::opaque(0x1d, 0x1f, 0x21).to_string(), "#1d1f21");
        assert_eq!(Rgba8::new(255, 0, 0, 128).to_string(), "#ff000080");
        assert_eq!(Rgba8::TRANSPARENT.to_string(), "#00000000");
    }

    #[test]
    fn colors_go_to_linear_light_and_back() {
        for channel in 0..=u8::MAX {
            let color = Rgba8::opaque(channel, 255 - channel, channel / 2);
            assert_eq!(Rgba8::from_linear(color.to_linear()), color);
        }
        assert_eq!(
            Rgba8::from_linear([1.5, -0.5, 0.5]),
            Rgba8::opaque(255, 0, 188)
        );
    }

    #[test]
    fn luminance_spans_zero_to_one() {
        assert!(Rgba8::BLACK.relative_luminance().abs() < 1e-12);
        assert!((Rgba8::WHITE.relative_luminance() - 1.0).abs() < 1e-12);
        // Mid-gray #777777 is the perceptual midpoint.
        let gray = Rgba8::opaque(0x77, 0x77, 0x77).relative_luminance();
        assert!((gray - 0.184).abs() < 0.001, "{gray}");
    }

    #[test]
    fn scheme_follows_the_background() {
        for (background, scheme) in [
            (Rgba8::BLACK, ColorScheme::Dark),
            (Rgba8::opaque(0x1d, 0x1f, 0x21), ColorScheme::Dark),
            (Rgba8::opaque(0x28, 0x2c, 0x34), ColorScheme::Dark),
            (Rgba8::opaque(0x76, 0x76, 0x76), ColorScheme::Dark),
            (Rgba8::opaque(0x79, 0x79, 0x79), ColorScheme::Light),
            (Rgba8::opaque(0xfd, 0xf6, 0xe3), ColorScheme::Light),
            (Rgba8::WHITE, ColorScheme::Light),
        ] {
            assert_eq!(
                ColorScheme::for_background(background),
                scheme,
                "{background}"
            );
        }
        assert_eq!(ColorScheme::Dark.to_string(), "dark");
        assert_eq!(ColorScheme::Light.to_string(), "light");
    }
}
