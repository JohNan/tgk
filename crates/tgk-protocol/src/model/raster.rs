//! Software rasterizer for the terminal reference model.

use super::store::{Anchor, Image, Placement};
use super::text::PlaceholderCell;
use super::{Area, Geometry, Screen, usize_from};

/// Rasterized RGBA framebuffer (straight alpha, row-major, transparent where uncovered).
#[derive(Clone, PartialEq, Eq)]
pub struct Canvas {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl std::fmt::Debug for Canvas {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Canvas")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// Source and destination rectangles for drawing an image onto a [`Canvas`].
#[derive(Debug, Clone, Copy)]
pub struct Drawing<'a> {
    /// Row-major straight-alpha RGBA image pixels.
    pub pixels: &'a [u8],
    /// Source image width in pixels.
    pub width: u32,
    /// Valid sampling bounds `[x, y, width, height]` in image pixels; samples outside are skipped.
    pub bounds: [u32; 4],
    /// Source rectangle `[left, top, right, bottom]` in image pixels.
    pub source: [f64; 4],
    /// Destination rectangle `[left, top, right, bottom]` in canvas pixels.
    pub destination: [f64; 4],
}

impl Canvas {
    /// Creates a fully transparent `width` × `height` RGBA canvas.
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            pixels: vec![0; usize_from(width) * usize_from(height) * 4],
        }
    }

    /// Composites `drawing` onto this canvas using exact pixel copies at 1:1 integer scale and
    /// bilinear filtering (clamped to `bounds`) otherwise, with kitty's alpha blending math.
    ///
    /// # Panics
    ///
    /// Panics if `drawing.bounds` is empty or lies outside `drawing.pixels`.
    pub fn draw(&mut self, drawing: &Drawing<'_>) {
        self.draw_at((0, 0), drawing);
    }

    /// Returns the canvas width in pixels.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Returns the canvas height in pixels.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Returns the raw row-major RGBA pixel buffer.
    #[must_use]
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// Returns the `[r, g, b, a]` pixel at `(x, y)`.
    ///
    /// # Panics
    ///
    /// Panics if `(x, y)` is outside the canvas dimensions.
    #[must_use]
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        assert!(
            x < self.width && y < self.height,
            "({x}, {y}) is outside the canvas"
        );
        let start = (usize_from(y) * usize_from(self.width) + usize_from(x)) * 4;
        let mut pixel = [0; 4];
        pixel.copy_from_slice(&self.pixels[start..start + 4]);
        pixel
    }

    fn draw_at(&mut self, origin: (i64, i64), drawing: &Drawing<'_>) {
        let [x, y, width, height] = drawing.bounds;
        let source = Source {
            pixels: drawing.pixels,
            stride: drawing.width,
            x,
            y,
            width,
            height,
        };
        let [source_left, source_top, source_right, source_bottom] = drawing.source;
        let [left, top, right, bottom] = drawing.destination;
        if right <= left || bottom <= top {
            return;
        }
        let (source_width, source_height) =
            (source_right - source_left, source_bottom - source_top);
        // A pixel is drawn if its center lies inside the destination, and the canvas.
        let (first_x, end_x) = (first_pixel(left), first_pixel(right));
        let (first_y, end_y) = (first_pixel(top), first_pixel(bottom));
        let columns = first_x.max(origin.0)..end_x.min(origin.0 + i64::from(self.width));
        let lines = first_y.max(origin.1)..end_y.min(origin.1 + i64::from(self.height));
        // Unscaled: the destination is the source's size, at whole pixels.
        let exact = (right - left - source_width).abs() < 1e-9
            && (bottom - top - source_height).abs() < 1e-9
            && source_left.fract() == 0.0
            && source_top.fract() == 0.0;
        let (texel_x, texel_y) = (floor_to_u32(source_left), floor_to_u32(source_top));
        let (bounds_right, bounds_bottom) = (f64::from(x + width), f64::from(y + height));
        for line in lines {
            let v = source_top + (pixel_center(line) - top) * source_height / (bottom - top);
            if v < f64::from(y) || v >= bounds_bottom {
                continue;
            }
            for column in columns.clone() {
                let u = source_left + (pixel_center(column) - left) * source_width / (right - left);
                if u < f64::from(x) || u >= bounds_right {
                    continue;
                }
                let pixel = if exact {
                    let texel = (
                        texel_x + offset(column - first_x),
                        texel_y + offset(line - first_y),
                    );
                    source.texel(texel.0, texel.1)
                } else {
                    source.sample(u, v)
                };
                self.blend(origin, column, line, pixel);
            }
        }
    }

    fn blend(&mut self, origin: (i64, i64), x: i64, y: i64, pixel: [u8; 4]) {
        let (x, y) = (x - origin.0, y - origin.1);
        let (Ok(x), Ok(y)) = (u32::try_from(x), u32::try_from(y)) else {
            return;
        };
        if x >= self.width || y >= self.height {
            return;
        }
        let start = (usize_from(y) * usize_from(self.width) + usize_from(x)) * 4;
        blend_over(&mut self.pixels[start..start + 4], pixel);
    }
}

/// Drawable item sorted by `(z_index, image_store_index, placement_order)`.
struct Item<'a> {
    key: (i32, usize, u64),
    image: &'a Image,
    placement: &'a Placement,
    run: Option<Run>,
}

/// Contiguous horizontal run of placeholder cells referencing consecutive columns of one image row.
#[derive(Debug, Clone, Copy)]
struct Run {
    first: PlaceholderCell,
    len: u32,
}

impl Run {
    fn continues(&self, cell: &PlaceholderCell) -> bool {
        let len = u16::try_from(self.len).unwrap_or(u16::MAX);
        cell.row == self.first.row
            && cell.col == self.first.col.saturating_add(len)
            && cell.image == self.first.image
            && cell.placement == self.first.placement
            && cell.image_row == self.first.image_row
            && cell.image_col == self.first.image_col + self.len
    }
}

pub(super) fn rasterize(screen: &Screen, geometry: Geometry, area: Area) -> Canvas {
    let (cell_width, cell_height) = (geometry.cell_width, geometry.cell_height);
    let mut canvas = Canvas::new(
        u32::from(area.cols) * cell_width,
        u32::from(area.rows) * cell_height,
    );
    let origin = (
        i64::from(area.col) * i64::from(cell_width),
        i64::from(area.row) * i64::from(cell_height),
    );
    let images = &screen.store.images;
    let mut items = Vec::new();
    for (index, image) in images.iter().enumerate() {
        for placement in &image.placements {
            if placement.anchor != Anchor::Virtual {
                items.push(Item {
                    key: (placement.z, index, placement.order),
                    image,
                    placement,
                    run: None,
                });
            }
        }
    }
    // Runs are found in whole rows, as kitty finds them, and drawn where they meet the area.
    let mut runs: Vec<Run> = Vec::new();
    screen.grid.placeholders(|cell| match runs.last_mut() {
        Some(run) if run.continues(&cell) => run.len += 1,
        _ => runs.push(Run {
            first: cell,
            len: 1,
        }),
    });
    for run in runs {
        let rows = area.row..area.row + area.rows;
        if !rows.contains(&run.first.row) {
            continue;
        }
        let Some(index) = images.iter().position(|image| image.id == run.first.image) else {
            continue;
        };
        let image = &images[index];
        if let Some(placement) = image.virtual_placement(run.first.placement) {
            // Placeholder cells are drawn below text, whatever the placement's z.
            items.push(Item {
                key: (-1, index, placement.order),
                image,
                placement,
                run: Some(run),
            });
        }
    }
    items.sort_by_key(|item| item.key);
    for item in items {
        match item.run {
            None => draw_placement(&mut canvas, origin, geometry, item.image, item.placement),
            Some(run) => draw_run(
                &mut canvas,
                origin,
                geometry,
                item.image,
                item.placement,
                run,
            ),
        }
    }
    canvas
}

/// Draws a direct cell-anchored placement using kitty's aspect-ratio and offset geometry.
fn draw_placement(
    canvas: &mut Canvas,
    origin: (i64, i64),
    geometry: Geometry,
    image: &Image,
    placement: &Placement,
) {
    let Anchor::Cell { col, row } = placement.anchor else {
        return;
    };
    let [source_x, source_y, source_width, source_height] = placement.source;
    if source_width == 0 || source_height == 0 {
        return;
    }
    let (cell_width, cell_height) = (
        f64::from(geometry.cell_width),
        f64::from(geometry.cell_height),
    );
    let [offset_x, offset_y] = placement.offset.map(f64::from);
    let [cols, rows] = placement.requested;
    let (width, height) = (f64::from(source_width), f64::from(source_height));
    let left = f64::from(col) * cell_width + offset_x;
    let top = f64::from(row) * cell_height + offset_y;
    let (right, bottom) = if rows > 0 {
        let bottom = (f64::from(row) + f64::from(rows)) * cell_height;
        let right = if cols > 0 {
            (f64::from(col) + f64::from(cols)) * cell_width
        } else {
            left + (bottom - top) * width / height
        };
        (right, bottom)
    } else {
        let right = if cols > 0 {
            (f64::from(col) + f64::from(cols)) * cell_width
        } else {
            left + width
        };
        (right, top + (right - left) * height / width)
    };
    let (x, y) = (f64::from(source_x), f64::from(source_y));
    canvas.draw_at(
        origin,
        &Drawing {
            pixels: &image.rgba,
            width: image.width,
            bounds: placement.source,
            source: [x, y, x + width, y + height],
            destination: [left, top, right, bottom],
        },
    );
}

/// Draws a contiguous run of virtual-placement placeholder cells using kitty's f32 fitting math.
///
/// The image is aspect-fitted and centered inside the virtual placement's cell box, then clipped
/// to the slice covered by `run`.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "matches kitty's f32 arithmetic and pixel truncation"
)]
fn draw_run(
    canvas: &mut Canvas,
    origin: (i64, i64),
    geometry: Geometry,
    image: &Image,
    placement: &Placement,
    run: Run,
) {
    let (cell_width, cell_height) = (geometry.cell_width, geometry.cell_height);
    let [cols, rows] = placement.extent;
    let (width, height) = (image.width, image.height);
    let wider = u64::from(width) * u64::from(rows) * u64::from(cell_height)
        > u64::from(height) * u64::from(cols) * u64::from(cell_width);
    // Use fused multiply-add to match kitty's arm64 single-rounding margin calculation.
    let (x_offset, y_offset, scale) = if wider {
        let scale = (cols * cell_width) as f32 / width.max(1) as f32;
        let margin = (-(height as f32)).mul_add(scale, (rows * cell_height) as f32);
        (0.0, margin / 2.0, scale)
    } else {
        let scale = (rows * cell_height) as f32 / height.max(1) as f32;
        let margin = (-(width as f32)).mul_add(scale, (cols * cell_width) as f32);
        (margin / 2.0, 0.0, scale)
    };
    let mut source_x = (run.first.image_col * cell_width) as f32 - x_offset;
    let mut source_y = (run.first.image_row * cell_height) as f32 - y_offset;
    source_x /= scale;
    source_y /= scale;
    let mut source_width = (run.len * cell_width) as f32 / scale;
    let mut source_height = cell_height as f32 / scale;
    let (mut col, mut row) = (u32::from(run.first.col), u32::from(run.first.row));
    let (mut cols_shown, mut rows_shown) = (run.len, 1);
    let (mut offset_x, mut offset_y) = (0, 0);
    if source_x < 0.0 {
        source_width += source_x;
        let margin = (-source_x * scale) as u32;
        source_x = 0.0;
        let skipped = margin / cell_width;
        offset_x = margin % cell_width;
        col += skipped;
        if cols_shown <= skipped {
            return;
        }
        cols_shown -= skipped;
    }
    if source_y < 0.0 {
        source_height += source_y;
        let margin = (-source_y * scale) as u32;
        source_y = 0.0;
        let skipped = margin / cell_height;
        offset_y = margin % cell_height;
        row += skipped;
        if rows_shown <= skipped {
            return;
        }
        rows_shown -= skipped;
    }
    if source_x + source_width > width as f32 {
        let beyond = ((source_x + source_width - width as f32) * scale) as u32 / cell_width;
        if cols_shown <= beyond {
            return;
        }
        source_width -= (beyond * cell_width) as f32 / scale;
        cols_shown -= beyond;
    }
    if source_y + source_height > height as f32 {
        let beyond = ((source_y + source_height - height as f32) * scale) as u32 / cell_height;
        if rows_shown <= beyond {
            return;
        }
        source_height -= (beyond * cell_height) as f32 / scale;
        rows_shown -= beyond;
    }
    // In texture coordinates, as kitty hands them to the GPU, then in image pixels.
    let texel = |value: f32, size: u32| f64::from(value / size as f32) * f64::from(size);
    let source = [
        texel(source_x, width),
        texel(source_y, height),
        texel(source_x + source_width, width),
        texel(source_y + source_height, height),
    ];
    let destination = [
        f64::from(col * cell_width + offset_x),
        f64::from(row * cell_height + offset_y),
        f64::from((col + cols_shown) * cell_width),
        f64::from((row + rows_shown) * cell_height),
    ];
    // Samples come from the whole image, as the GPU clamps them to its edges.
    canvas.draw_at(
        origin,
        &Drawing {
            pixels: &image.rgba,
            width,
            bounds: [0, 0, width, height],
            source,
            destination,
        },
    );
}

/// A rectangle of an image to sample.
struct Source<'a> {
    /// The image's pixels, `stride` pixels to a row.
    pixels: &'a [u8],
    stride: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl Source<'_> {
    fn texel(&self, x: u32, y: u32) -> [u8; 4] {
        let start = (usize_from(y) * usize_from(self.stride) + usize_from(x)) * 4;
        let mut texel = [0; 4];
        texel.copy_from_slice(&self.pixels[start..start + 4]);
        texel
    }

    /// The color at `u`, `v` in image pixels, interpolated bilinearly between the centers of
    /// the four nearest pixels, and clamped to the edges of the rectangle.
    fn sample(&self, u: f64, v: f64) -> [u8; 4] {
        let (left, right, x_weight) = Self::axis(u, self.x, self.width);
        let (top, bottom, y_weight) = Self::axis(v, self.y, self.height);
        let corners = [
            self.texel(left, top),
            self.texel(right, top),
            self.texel(left, bottom),
            self.texel(right, bottom),
        ];
        let mut pixel = [0; 4];
        for (channel, value) in pixel.iter_mut().enumerate() {
            let [top_left, top_right, bottom_left, bottom_right] =
                corners.map(|corner| f64::from(corner[channel]));
            let upper = top_left * (1.0 - x_weight) + top_right * x_weight;
            let lower = bottom_left * (1.0 - x_weight) + bottom_right * x_weight;
            *value = round_to_u8(upper * (1.0 - y_weight) + lower * y_weight);
        }
        pixel
    }

    /// The two pixels along one axis around `position`, and the weight of the second.
    fn axis(position: f64, start: u32, len: u32) -> (u32, u32, f64) {
        let last = f64::from(start + len - 1);
        let center = (position - 0.5).clamp(f64::from(start), last);
        let floor = center.floor();
        let first = floor_to_u32(floor);
        (first, (first + 1).min(start + len - 1), center - floor)
    }
}

/// Composites straight-alpha `source` over `target` using kitty's exact integer/f32 blending math.
pub(super) fn blend_over(target: &mut [u8], source: [u8; 4]) {
    let alpha = u32::from(source[3]);
    if alpha == 255 {
        target.copy_from_slice(&source);
        return;
    }
    if alpha == 0 {
        return;
    }
    let target_alpha = u32::from(target[3]);
    let inverse = 255 - alpha;
    let denominator = alpha * 255 + target_alpha * inverse;
    for channel in 0..3 {
        let numerator = u32::from(source[channel]) * alpha * 255
            + u32::from(target[channel]) * target_alpha * inverse;
        target[channel] = divide_like_kitty(numerator, denominator);
    }
    target[3] = div255_round(denominator);
}

/// `numerator / denominator` in single precision, rounded to nearest with ties to even: kitty
/// converts both to `float` and rounds with `lrintf`.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "kitty's arithmetic, reproduced: single precision, and a result within 0..=255"
)]
fn divide_like_kitty(numerator: u32, denominator: u32) -> u8 {
    (numerator as f32 / denominator as f32).round_ties_even() as u8
}

/// `value / 255` rounded, exact for `value <= 255 × 255`, as kitty computes it.
fn div255_round(value: u32) -> u8 {
    let shifted = value + 128;
    u8::try_from((shifted + (shifted >> 8)) >> 8).unwrap_or(u8::MAX)
}

/// The first pixel whose center is at or after `edge`.
#[expect(
    clippy::cast_possible_truncation,
    reason = "screen coordinates are far inside the range of i64"
)]
fn first_pixel(edge: f64) -> i64 {
    (edge - 0.5).ceil() as i64
}

fn pixel_center(pixel: i64) -> f64 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "screen coordinates are far inside the exact range of f64"
    )]
    let pixel = pixel as f64;
    pixel + 0.5
}

/// A distance in pixels within a placement, which fits 32 bits.
fn offset(distance: i64) -> u32 {
    u32::try_from(distance).unwrap_or(0)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is clamped to 0..=255 first"
)]
fn round_to_u8(value: f64) -> u8 {
    value.round().clamp(0.0, 255.0) as u8
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is a pixel coordinate within an image, clamped to it"
)]
fn floor_to_u32(value: f64) -> u32 {
    value.floor().clamp(0.0, f64::from(u32::MAX)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blending_matches_kittys_arithmetic() {
        let blend = |target: [u8; 4], source: [u8; 4]| {
            let mut target = target;
            blend_over(&mut target, source);
            target
        };
        // Opaque and fully transparent sources.
        assert_eq!(blend([1, 2, 3, 4], [9, 8, 7, 255]), [9, 8, 7, 255]);
        assert_eq!(blend([1, 2, 3, 4], [9, 8, 7, 0]), [1, 2, 3, 4]);
        // Half over opaque: (200·128·255 + 100·255·127) / (128·255 + 255·127) = 150.196…
        assert_eq!(blend([100, 0, 0, 255], [200, 0, 0, 128]), [150, 0, 0, 255]);
        // Over transparent, the source as it is.
        assert_eq!(
            blend([0, 0, 0, 0], [200, 100, 50, 128]),
            [200, 100, 50, 128]
        );
        // Half over half: alpha 128 + 128·127/255 = 191.75 → 192.
        assert_eq!(blend([0, 0, 0, 128], [255, 255, 255, 128])[3], 192);
    }

    #[test]
    fn blending_agrees_with_the_formula_everywhere() {
        // The over operator in real numbers, against the integer version, for a spread of
        // values: they never differ by more than rounding.
        for source_alpha in (1..255).step_by(7) {
            for target_alpha in (0..=255).step_by(17) {
                for (source, target) in [(0, 255), (255, 0), (13, 200), (128, 127)] {
                    let mut pixel = [target, target, target, u8::try_from(target_alpha).unwrap()];
                    let alpha = u8::try_from(source_alpha).unwrap();
                    blend_over(&mut pixel, [source, source, source, alpha]);
                    let (a, b) = (
                        f64::from(source_alpha) / 255.0,
                        f64::from(target_alpha) / 255.0,
                    );
                    let out_alpha = a + b * (1.0 - a);
                    let color =
                        (f64::from(source) * a + f64::from(target) * b * (1.0 - a)) / out_alpha;
                    // Single precision costs kitty a little at the rounding boundaries.
                    assert!((f64::from(pixel[0]) - color).abs() <= 0.5 + 1e-3);
                    assert!((f64::from(pixel[3]) - out_alpha * 255.0).abs() <= 0.5 + 1e-6);
                }
            }
        }
    }

    #[test]
    fn div255_rounds_to_nearest() {
        for value in 0..=255 * 255 {
            let expected = (f64::from(value) / 255.0).round();
            assert_eq!(f64::from(div255_round(value)), expected, "{value}");
        }
    }

    #[test]
    fn canvases_read_pixels_and_hide_them_from_debug() {
        let mut canvas = Canvas::new(3, 2);
        canvas.pixels[(3 + 2) * 4] = 9;
        assert_eq!(canvas.pixel(2, 1), [9, 0, 0, 0]);
        assert_eq!(format!("{canvas:?}"), "Canvas { width: 3, height: 2, .. }");
    }
}
