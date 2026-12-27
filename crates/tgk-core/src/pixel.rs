//! Pixel formats and alpha representations.

use std::fmt;

/// Memory layout of a single pixel (8 bits per channel, in byte order).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PixelFormat {
    /// Blue, green, red, alpha (native output of Ladybird's compositor).
    Bgra8,
    /// Red, green, blue, alpha (Terminal Graphics Protocol `f=32`).
    Rgba8,
    /// Red, green, blue without alpha (Terminal Graphics Protocol `f=24`).
    Rgb8,
}

impl PixelFormat {
    /// Number of bytes per pixel.
    #[must_use]
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Bgra8 | Self::Rgba8 => 4,
            Self::Rgb8 => 3,
        }
    }

    /// Returns `true` if the format includes an alpha channel.
    #[must_use]
    pub const fn has_alpha(self) -> bool {
        match self {
            Self::Bgra8 | Self::Rgba8 => true,
            Self::Rgb8 => false,
        }
    }
}

impl fmt::Display for PixelFormat {
    /// Formats as `"BGRA8"`, `"RGBA8"`, or `"RGB8"`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Bgra8 => "BGRA8",
            Self::Rgba8 => "RGBA8",
            Self::Rgb8 => "RGB8",
        })
    }
}

/// Whether RGB color channels have been premultiplied by alpha.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlphaMode {
    /// RGB channels are premultiplied by alpha (standard compositor output).
    Premultiplied,
    /// RGB channels are independent of alpha (required by the Terminal Graphics Protocol).
    Straight,
}

impl fmt::Display for AlphaMode {
    /// Formats as `"premultiplied"` or `"straight"`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Premultiplied => "premultiplied",
            Self::Straight => "straight",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_alpha() {
        assert_eq!(PixelFormat::Bgra8.bytes_per_pixel(), 4);
        assert_eq!(PixelFormat::Rgba8.bytes_per_pixel(), 4);
        assert_eq!(PixelFormat::Rgb8.bytes_per_pixel(), 3);
        assert!(PixelFormat::Bgra8.has_alpha() && PixelFormat::Rgba8.has_alpha());
        assert!(!PixelFormat::Rgb8.has_alpha());
    }

    #[test]
    fn display() {
        assert_eq!(PixelFormat::Bgra8.to_string(), "BGRA8");
        assert_eq!(AlphaMode::Premultiplied.to_string(), "premultiplied");
    }
}
