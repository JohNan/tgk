//! Signed-distance-field (SDF) shape painting for pixel-rendered UI chrome.
//!
//! Each shape is defined by a signed distance function (negative inside, positive outside).
//! Pixels are filled by sampling coverage at the pixel center and anti-aliasing edges in
//! linear light.

use std::sync::LazyLock;

use tgk_core::{AlphaMode, FrameBuffer, PixelFormat, PixelSize, Rgba8};

/// A 2D point in pixels from the canvas's top-left corner.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Point {
    pub(crate) x: f32,
    pub(crate) y: f32,
}

/// Convenience constructor for a [`Point`].
pub(crate) const fn point(x: f32, y: f32) -> Point {
    Point { x, y }
}

/// An axis-aligned rectangle in pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Rect {
    pub(crate) left: f32,
    pub(crate) top: f32,
    pub(crate) right: f32,
    pub(crate) bottom: f32,
}

impl Rect {
    pub(crate) fn width(&self) -> f32 {
        self.right - self.left
    }

    pub(crate) fn height(&self) -> f32 {
        self.bottom - self.top
    }

    /// Returns `true` if the pixel with top-left corner `(left, top)` lies completely inside.
    fn holds(&self, left: f32, top: f32) -> bool {
        left >= self.left && left + 1.0 <= self.right && top >= self.top && top + 1.0 <= self.bottom
    }

    /// Returns this rectangle shrunk by `by` pixels on every side.
    pub(crate) fn inset(&self, by: f32) -> Self {
        Self {
            left: self.left + by,
            top: self.top + by,
            right: self.right - by,
            bottom: self.bottom - by,
        }
    }
}

/// Unsigned distance from `p` to the line segment `a..=b`.
pub(crate) fn segment(p: Point, a: Point, b: Point) -> f32 {
    let (px, py) = (p.x - a.x, p.y - a.y);
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let length = dx * dx + dy * dy;
    let h = if length > 0.0 {
        ((px * dx + py * dy) / length).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (px - dx * h).hypot(py - dy * h)
}

/// Signed distance from `p` to a rounded rectangle with corner radius `radius`.
pub(crate) fn rounded_rect(p: Point, rect: Rect, radius: f32) -> f32 {
    let radius = radius.min(rect.width() / 2.0).min(rect.height() / 2.0);
    let center = point(
        f32::midpoint(rect.left, rect.right),
        f32::midpoint(rect.top, rect.bottom),
    );
    let qx = (p.x - center.x).abs() - (rect.width() / 2.0 - radius);
    let qy = (p.y - center.y).abs() - (rect.height() / 2.0 - radius);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius
}

/// Unsigned distance from `p` to a circular arc around `center` with `radius`, starting at
/// `start` radians and sweeping clockwise by `sweep` radians (+x right, +y down).
pub(crate) fn arc(p: Point, center: Point, radius: f32, start: f32, sweep: f32) -> f32 {
    let (dx, dy) = (p.x - center.x, p.y - center.y);
    let along = (dy.atan2(dx) - start).rem_euclid(std::f32::consts::TAU);
    if along <= sweep {
        return (dx.hypot(dy) - radius).abs();
    }
    let end = |angle: f32| {
        point(
            center.x + radius * angle.cos(),
            center.y + radius * angle.sin(),
        )
    };
    let (a, b) = (end(start), end(start + sweep));
    (p.x - a.x)
        .hypot(p.y - a.y)
        .min((p.x - b.x).hypot(p.y - b.y))
}

/// Signed distance from `p` to the triangle `(a, b, c)`.
pub(crate) fn triangle(p: Point, a: Point, b: Point, c: Point) -> f32 {
    let edge = segment(p, a, b).min(segment(p, b, c)).min(segment(p, c, a));
    let side = |from: Point, to: Point| {
        (to.x - from.x) * (p.y - from.y) - (to.y - from.y) * (p.x - from.x) >= 0.0
    };
    let inside = side(a, b) == side(b, c) && side(b, c) == side(c, a);
    if inside { -edge } else { edge }
}

/// An opaque BGRA pixel canvas for painting chrome sprites.
#[derive(Debug)]
pub(crate) struct Canvas {
    frame: FrameBuffer,
}

impl Canvas {
    /// Creates a canvas of `size` filled with `background`.
    pub(crate) fn new(size: PixelSize, background: Rgba8) -> Self {
        let mut frame = FrameBuffer::new(size, PixelFormat::Bgra8, AlphaMode::Straight);
        let pixel = bgra(background);
        for out in frame.pixels_mut().as_chunks_mut::<4>().0 {
            *out = pixel;
        }
        Self { frame }
    }

    /// Fills `shape` inside `bounds` with `color`.
    pub(crate) fn fill(&mut self, bounds: Rect, color: Rgba8, shape: impl Fn(Point) -> f32) {
        self.fill_knowing(bounds, color, Known::default(), shape);
    }

    /// Like [`fill`](Self::fill), but skips SDF evaluation inside regions marked as definitely
    /// covered or clear in `known`.
    pub(crate) fn fill_knowing(
        &mut self,
        bounds: Rect,
        color: Rgba8,
        known: Known,
        shape: impl Fn(Point) -> f32,
    ) {
        let size = self.frame.size();
        // Float-to-u32 casts saturate to 0 for negative values.
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "saturating cast clamped to canvas bounds"
        )]
        let clamp = |value: f32, limit: u32| (value as u32).min(limit);
        let (left, right) = (
            clamp(bounds.left.floor() - 1.0, size.width),
            clamp(bounds.right.ceil() + 1.0, size.width),
        );
        let (top, bottom) = (
            clamp(bounds.top.floor() - 1.0, size.height),
            clamp(bounds.bottom.ceil() + 1.0, size.height),
        );
        let (solid, paint) = (bgra(color), color.to_linear());
        for y in top..bottom {
            let row = self.frame.row_mut(y).as_chunks_mut::<4>().0;
            for x in left..right {
                #[expect(clippy::cast_precision_loss, reason = "canvas dimensions fit in f32")]
                let (left, top) = (x as f32, y as f32);
                let coverage = if known.covered.is_some_and(|rect| rect.holds(left, top)) {
                    1.0
                } else if known.clear.is_some_and(|rect| rect.holds(left, top)) {
                    0.0
                } else {
                    (0.5 - shape(point(left + 0.5, top + 0.5))).clamp(0.0, 1.0)
                };
                let pixel = &mut row[x as usize];
                if coverage >= 1.0 {
                    *pixel = solid;
                } else if coverage > 0.0 {
                    // Blend anti-aliased edge pixels in linear light.
                    let [blue, green, red, _] = *pixel;
                    let under = [red, green, blue].map(|channel| LINEAR[usize::from(channel)]);
                    let mut mixed = [0.0; 3];
                    for ((out, below), above) in mixed.iter_mut().zip(under).zip(paint) {
                        *out = below + (above - below) * f64::from(coverage);
                    }
                    *pixel = bgra(Rgba8::from_linear(mixed));
                }
            }
        }
    }

    /// Finishes painting and returns a fully damaged [`FrameBuffer`].
    pub(crate) fn into_frame(mut self) -> FrameBuffer {
        let whole = tgk_core::PixelRect::from_size(self.frame.size());
        self.frame.damage_mut().set_rect(whole);
        self.frame
    }
}

/// Precomputed sRGB-to-linear lookup table matching [`Rgba8::to_linear`].
static LINEAR: LazyLock<[f64; 256]> = LazyLock::new(|| {
    let mut table = [0.0; 256];
    for (slot, channel) in table.iter_mut().zip(0..=u8::MAX) {
        [*slot, _, _] = Rgba8::opaque(channel, 0, 0).to_linear();
    }
    table
});

/// Fast-path rectangles where SDF coverage is known to be 1.0 (`covered`) or 0.0 (`clear`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Known {
    pub(crate) covered: Option<Rect>,
    pub(crate) clear: Option<Rect>,
}

/// Converts an opaque [`Rgba8`] color to BGRA bytes.
fn bgra(color: Rgba8) -> [u8; 4] {
    [color.b, color.g, color.r, 255]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(frame: &FrameBuffer, x: u32, y: u32) -> [u8; 4] {
        let view = frame.view();
        let [blue, green, red, alpha] = view.span(y, x, 1).try_into().expect("a pixel");
        [red, green, blue, alpha]
    }

    #[test]
    fn distances_are_negative_inside_shapes() {
        let rect = Rect {
            left: 0.0,
            top: 0.0,
            right: 10.0,
            bottom: 4.0,
        };
        assert!((rounded_rect(point(5.0, 2.0), rect, 2.0) + 2.0).abs() < 1e-5);
        assert!((rounded_rect(point(12.0, 2.0), rect, 2.0) - 2.0).abs() < 1e-5);
        let corner = rounded_rect(point(0.0, 0.0), rect, 2.0);
        assert!((corner - (2.0f32.hypot(2.0) - 2.0)).abs() < 1e-5);
        assert!((segment(point(5.0, 3.0), point(0.0, 0.0), point(10.0, 0.0)) - 3.0).abs() < 1e-5);
        assert!((segment(point(-3.0, 4.0), point(0.0, 0.0), point(10.0, 0.0)) - 5.0).abs() < 1e-5);
        let quarter = std::f32::consts::FRAC_PI_2;
        let center = point(0.0, 0.0);
        // Quarter arc sweeping clockwise from +x to +y (so -y is outside).
        assert!(arc(point(0.0, 5.0), center, 5.0, 0.0, quarter).abs() < 1e-5);
        assert!((arc(point(0.0, -5.0), center, 5.0, 0.0, quarter) - 50f32.sqrt()).abs() < 1e-4);
        // Both winding orders should produce identical signed distances.
        let (a, b, c) = (point(0.0, 0.0), point(6.0, 0.0), point(0.0, 6.0));
        for (a, b, c) in [(a, b, c), (a, c, b)] {
            assert!((triangle(point(1.0, 2.0), a, b, c) + 1.0).abs() < 1e-5);
            assert!((triangle(point(-2.0, 3.0), a, b, c) - 2.0).abs() < 1e-5);
        }
    }

    #[test]
    fn shapes_cover_pixels_with_smooth_edges() {
        let background = Rgba8::opaque(30, 30, 30);
        let mut canvas = Canvas::new(PixelSize::new(8, 4), background);
        let bounds = Rect {
            left: 2.0,
            top: 0.0,
            right: 5.5,
            bottom: 4.0,
        };
        canvas.fill(bounds, Rgba8::WHITE, |p| rounded_rect(p, bounds, 0.0));
        let frame = canvas.into_frame();
        assert_eq!(pixel(&frame, 0, 1), [30, 30, 30, 255]);
        assert_eq!(pixel(&frame, 3, 1), [255, 255, 255, 255]);
        // Half-covered edge pixel blended in linear light.
        let [r, g, b, a] = pixel(&frame, 5, 1);
        assert_eq!((r, a), (189, 255));
        assert_eq!((g, b), (189, 189));
        assert_eq!(pixel(&frame, 6, 1), [30, 30, 30, 255]);
        // Deliberately mismatched `Known` hints verify the SDF is skipped for those rects.
        let mut canvas = Canvas::new(PixelSize::new(8, 4), background);
        let known = Known {
            covered: Some(Rect {
                left: 1.0,
                top: 0.0,
                right: 2.0,
                bottom: 4.0,
            }),
            clear: Some(Rect {
                left: 3.0,
                top: 0.0,
                right: 4.0,
                bottom: 4.0,
            }),
        };
        canvas.fill_knowing(bounds, Rgba8::WHITE, known, |p| {
            rounded_rect(p, bounds, 0.0)
        });
        let frame = canvas.into_frame();
        assert_eq!(pixel(&frame, 1, 1), [255, 255, 255, 255]);
        assert_eq!(pixel(&frame, 3, 1), [30, 30, 30, 255]);
        assert_eq!(pixel(&frame, 4, 1), [255, 255, 255, 255]);
        assert_eq!(
            frame.damage().bounds(),
            Some(tgk_core::PixelRect::new(0, 0, 8, 4))
        );
    }
}
