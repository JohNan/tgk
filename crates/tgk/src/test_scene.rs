//! Randomized scene that changes step by step, for tests that need varied content.

use tgk_core::{AlphaMode, FrameBuffer, PixelFormat, PixelPoint, PixelRect, PixelSize};

use crate::test_rng::Rng;

/// Premultiplied BGRA image that tests update step by step.
pub(crate) struct Scene {
    size: PixelSize,
    pixels: Vec<[u8; 4]>,
    /// When true, every painted region is opaque.
    opaque: bool,
    pub(crate) rng: Rng,
}

impl Scene {
    pub(crate) fn new(size: PixelSize, seed: u64) -> Self {
        let mut scene = Self {
            size,
            pixels: vec![[0; 4]; size.width as usize * size.height as usize],
            opaque: seed % 4 < 2,
            rng: Rng::new(seed),
        };
        scene.paint(PixelRect::from_size(size));
        scene
    }

    /// Returns a random rectangle inside the scene, up to `most` pixels on each side.
    pub(crate) fn rect(&mut self, most: u32) -> PixelRect {
        let width = 1 + self.rng.below(most.min(self.size.width));
        let height = 1 + self.rng.below(most.min(self.size.height));
        let x = self.rng.below(self.size.width - width + 1);
        let y = self.rng.below(self.size.height - height + 1);
        PixelRect::new(x, y, width, height)
    }

    /// Fills `rect` with synthetic text-like strokes, a gradient, or noise (opaque or translucent).
    pub(crate) fn paint(&mut self, rect: PixelRect) {
        let kind = self.rng.below(4);
        let seed = self.rng.byte();
        let clear = self.rng.below(4) == 0 && !self.opaque;
        let alpha = if clear { 128 } else { 255 };
        for y in rect.y..rect.bottom() {
            for x in rect.x..rect.right() {
                let byte = |value: u32| value.to_le_bytes()[0];
                let color = match kind {
                    // Flat background with scattered strokes.
                    0 | 1 if self.rng.below(6) > 0 => [seed, 240, 250],
                    0 | 1 => [seed, byte(x % 3 * 90), byte(y % 5 * 40)],
                    2 => [byte(x / 2), byte(y / 2), seed],
                    _ => [self.rng.byte(), self.rng.byte(), self.rng.byte()],
                };
                self.pixels[(y * self.size.width + x) as usize] = premultiplied(color, alpha);
            }
        }
    }

    /// Scrolls `rect` horizontally or vertically by up to 30 pixels and fills the revealed area.
    pub(crate) fn scroll(&mut self, rect: PixelRect) {
        let by = self.rng.below(61).cast_signed() - 30;
        if self.rng.below(4) == 0 {
            self.shift(rect, (by, 0));
        } else {
            self.shift(rect, (0, by));
        }
    }

    /// Shifts `rect` by `(dx, dy)` (copying each pixel from `(x + dx, y + dy)`) and fills exposed
    /// pixels with random colors.
    pub(crate) fn shift(&mut self, rect: PixelRect, (dx, dy): (i32, i32)) {
        let before = self.pixels.clone();
        let at = |x: u32, y: u32| (y * self.size.width + x) as usize;
        for y in rect.y..rect.bottom() {
            for x in rect.x..rect.right() {
                let source = x.checked_add_signed(dx).zip(y.checked_add_signed(dy));
                let source = source.filter(|&(x, y)| rect.contains(PixelPoint::new(x, y)));
                self.pixels[at(x, y)] = match source {
                    Some((x, y)) => before[at(x, y)],
                    None => [self.rng.byte(), self.rng.byte(), self.rng.byte(), 255],
                };
            }
        }
    }

    pub(crate) fn frame(&self) -> FrameBuffer {
        let pixels = self.pixels.as_flattened().to_vec();
        let mut frame = FrameBuffer::from_pixels(
            pixels,
            self.size,
            PixelFormat::Bgra8,
            AlphaMode::Premultiplied,
        )
        .expect("the size fits the pixels");
        frame.damage_mut().set_rect(PixelRect::from_size(self.size));
        frame
    }
}

/// The premultiplied BGRA pixel of `[blue, green, red]`, straight, and `alpha`.
pub(crate) fn premultiplied([blue, green, red]: [u8; 3], alpha: u8) -> [u8; 4] {
    let scale = |channel: u8| {
        u8::try_from(u16::from(channel) * u16::from(alpha) / 255).expect("at most 255")
    };
    [scale(blue), scale(green), scale(red), alpha]
}
