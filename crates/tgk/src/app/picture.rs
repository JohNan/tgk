//! One-shot inline images and terminal-played animations written into scrollback.

use std::num::NonZeroU32;
use std::time::Duration;

use tgk_core::kernel::{DisplayP3, Downscaler};
use tgk_core::{CellSize, FrameView, GridSize, PixelFormat, PixelSize};
use tgk_protocol::kitty::{
    AnimationControl, AnimationState, FrameEdit, ImageId, Medium, Pixels, Placement, PlacementId,
    Quiet, Transmit,
};
use tgk_protocol::placeholder;
use tgk_protocol::sequence::{self, Framing};

use super::{App, AppError, Fence, print_placeholders};
use crate::image::{self, Cells, Fit, ImageFile};
use crate::png::{Compression, encode_rgba};
use crate::transport::{Stager, SystemStore, Transport};

/// Cap total animation pixel data at 128 MiB (Ghostty defaults to a 320 MiB total image cache).
const ANIMATION_BUDGET: usize = 128 << 20;

/// Browser-standard fallback duration for zero or ultra-short animation frames (<= 10 ms).
const DEFAULT_FRAME_TIME: Duration = Duration::from_millis(100);

struct Picture {
    size: PixelSize,
    pixels: Vec<u8>,
    opaque: bool,
    placement: Placement,
}

#[derive(Debug, Clone, Copy)]
struct Placing {
    placement: Placement,
    framing: Framing,
}

fn placement_over(cols: Option<u16>, rows: Option<u16>) -> Placement {
    let placement = Placement::new().id(PlacementId::ONE).keep_cursor();
    if cols.is_none() && rows.is_none() {
        return placement;
    }
    placement.cells(cols.map_or(0, u32::from), rows.map_or(0, u32::from))
}

impl Picture {
    /// Passes the picture's pixels to `send`, either staged via `objects` or encoded inline as PNG.
    fn send(
        &self,
        png: bool,
        objects: &mut Stager,
        send: impl FnOnce(Pixels<'_>),
    ) -> Result<(), AppError> {
        if png {
            let data = encode_rgba(&self.pixels, self.size, self.opaque, Compression::Fast);
            send(Pixels::png(Medium::Inline(&data)));
            return Ok(());
        }
        let data = objects
            .stage(self.pixels.len(), |out| {
                out.copy_from_slice(&self.pixels);
            })
            .map_err(|error| AppError::Present(error.into()))?;
        send(data.pixels(self.size));
        Ok(())
    }
}

fn target(size: PixelSize, cell: CellSize, cells: Cells) -> PixelSize {
    let scale = match (cells.cols, cells.rows) {
        (Some(cols), _) => f64::from(cols) * f64::from(cell.width_px) / f64::from(size.width),
        (None, Some(rows)) => f64::from(rows) * f64::from(cell.height_px) / f64::from(size.height),
        (None, None) => return size,
    };
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "positive dimensions bounded by u32 source size"
    )]
    let scaled = |side: u32| ((f64::from(side) * scale).round() as u32).max(1);
    PixelSize::new(scaled(size.width), scaled(size.height))
}

fn picture(
    frame: FrameView<'_>,
    cell: CellSize,
    cells: Cells,
    colors: Option<&DisplayP3>,
) -> Picture {
    let size = frame.size();
    let (mut rgba, opaque) = frame.to_straight_rgba();
    // Apply color conversion after downscaling so we only convert pixels we actually send.
    let shown = target(size, cell, cells);
    if shown.width < size.width && shown.height <= size.height {
        let mut scaled = vec![0; shown.width as usize * shown.height as usize * 4];
        Downscaler::new(size, shown).run(&rgba, &mut scaled, PixelFormat::Rgba8, opaque);
        if let Some(colors) = colors {
            colors.convert_rgba(&mut scaled);
        }
        return Picture {
            size: shown,
            pixels: scaled,
            opaque,
            placement: placement_over(None, None),
        };
    }
    if let Some(colors) = colors {
        colors.convert_rgba(&mut rgba);
    }
    Picture {
        size,
        pixels: rgba,
        opaque,
        placement: placement_over(cells.cols, cells.rows),
    }
}

/// Normalizes an animation frame delay, replacing delays `<= 10 ms` with 100 ms to match web
/// browser behavior.
#[must_use]
pub fn frame_time(duration: Duration) -> Duration {
    if duration <= Duration::from_millis(10) {
        DEFAULT_FRAME_TIME
    } else {
        duration
    }
}

fn gap(duration: Duration) -> i32 {
    i32::try_from(frame_time(duration).as_millis()).unwrap_or(i32::MAX)
}

impl App {
    /// Returns the usable cell area for an inline picture, clamped to the terminal width and
    /// `rows - 1` (leaving room for the prompt line below).
    #[must_use]
    pub fn inline_area(&self, area: Option<GridSize>) -> GridSize {
        let room = GridSize::new(self.grid.cols, self.grid.rows.saturating_sub(1).max(1));
        area.map_or(room, |area| {
            GridSize::new(area.cols.min(room.cols), area.rows.min(room.rows))
        })
    }

    fn picture_cell(&self) -> Result<CellSize, AppError> {
        if !self.capabilities().graphics.is_supported() {
            return Err(AppError::no_graphics(self.capabilities()));
        }
        self.cell.ok_or(AppError::NoCellSize)
    }

    /// Displays a PNG [`ImageFile`] inline at the cursor in scrollback and leaves the cursor on
    /// the line below it.
    ///
    /// Fits the image into `area` (defaulting to [`App::inline_area`]) according to `fit`. When
    /// the terminal can read local files directly, only the path is sent; otherwise the file
    /// bytes are sent via shared memory or inline base64. Waits until the terminal acknowledges
    /// the image.
    ///
    /// # Errors
    ///
    /// Returns [`AppError`] if the terminal lacks graphics or cell-size support, rejects or fails
    /// to acknowledge the image, reading the file fails, or the session is interrupted.
    pub fn show_image(
        &mut self,
        image: &ImageFile,
        fit: Fit,
        area: Option<GridSize>,
    ) -> Result<(), AppError> {
        let cell = self.picture_cell()?;
        let by_path = match self.options.transport {
            None => self.capabilities().graphics.file.works(),
            Some(Transport::TempFile) => true,
            Some(Transport::SharedMemory | Transport::Inline) => false,
        };
        // Read before scrolling the terminal so I/O failures leave the screen untouched.
        let bytes = if by_path {
            None
        } else {
            Some(image.read().map_err(AppError::Image)?)
        };
        let cells = image::fit(image.size(), cell, self.inline_area(area), fit);
        let placement = placement_over(cells.cols, cells.rows);
        let in_shared_memory = self.options.transport == Some(Transport::SharedMemory);
        let staging = Transport::SharedMemory;
        let span = cells.span;
        self.place_inline(span, placement, staging, |id, placing, objects, out| {
            let png = |medium| {
                Transmit::new(id, Pixels::png(medium))
                    .display(placing.placement)
                    .quiet(Quiet::ErrorsOnly)
                    .framing(placing.framing)
            };
            match &bytes {
                None => {
                    let path = image.path().as_os_str().as_encoded_bytes();
                    png(Medium::File { path, size: None }).encode(out);
                }
                Some(bytes) if in_shared_memory => {
                    let data = objects
                        .stage(bytes.len(), |target| target.copy_from_slice(bytes))
                        .map_err(|error| AppError::Present(error.into()))?;
                    png(data.medium()).encode(out);
                }
                Some(bytes) => png(Medium::Inline(bytes)).encode(out),
            }
            Ok(())
        })
    }

    /// Displays a rendered [`FrameView`] inline at the cursor in scrollback and leaves the cursor
    /// on the line below it.
    ///
    /// Images larger than their target cell area are downscaled locally for crisp quality;
    /// smaller images are scaled up by the terminal. Waits until the terminal acknowledges the
    /// image.
    ///
    /// # Errors
    ///
    /// Returns [`AppError`] if the terminal lacks graphics or cell-size support, rejects or fails
    /// to acknowledge the image, staging fails, or the session is interrupted.
    pub fn show_frame(
        &mut self,
        frame: FrameView<'_>,
        fit: Fit,
        area: Option<GridSize>,
    ) -> Result<(), AppError> {
        let cell = self.picture_cell()?;
        let cells = image::fit(frame.size(), cell, self.inline_area(area), fit);
        let picture = picture(frame, cell, cells, self.color_correction().conversion());
        let transport = self.transport();
        let png = transport == Transport::Inline && self.capabilities().graphics.updates.png;
        let span = cells.span;
        self.place_inline(
            span,
            picture.placement,
            transport,
            |id, placing, objects, out| {
                picture.send(png, objects, |pixels| {
                    Transmit::new(id, pixels)
                        .display(placing.placement)
                        .quiet(Quiet::ErrorsOnly)
                        .framing(placing.framing)
                        .encode(out);
                })
            },
        )
    }

    /// Displays an animated sequence inline at the cursor that continues playing natively in the
    /// terminal after the process exits.
    ///
    /// Plays `plays` times, or loops forever when `plays` is `None`. Frame durations `<= 10 ms`
    /// are normalized to 100 ms (matching web browsers). If the terminal does not support
    /// animations, or the total uncompressed pixel data would exceed 128 MiB, only the first
    /// frame is shown as a still image.
    ///
    /// # Errors
    ///
    /// Same error conditions as [`App::show_frame`].
    ///
    /// # Panics
    ///
    /// Panics if `frames` is empty or if frames have mismatched dimensions.
    pub fn show_animation(
        &mut self,
        frames: &[(FrameView<'_>, Duration)],
        plays: Option<NonZeroU32>,
        fit: Fit,
        area: Option<GridSize>,
    ) -> Result<(), AppError> {
        assert!(!frames.is_empty(), "animation must have at least one frame");
        let size = frames[0].0.size();
        assert!(
            frames.iter().all(|(frame, _)| frame.size() == size),
            "all animation frames must have the same dimensions"
        );
        let cell = self.picture_cell()?;
        let cells = image::fit(size, cell, self.inline_area(area), fit);
        let shown = target(size, cell, cells).area().min(size.area());
        let total = usize::try_from(shown)
            .unwrap_or(usize::MAX)
            .saturating_mul(4)
            .saturating_mul(frames.len());
        let updates = self.capabilities().graphics.updates;
        let animates = updates.edits;
        if frames.len() == 1 || !animates || total > ANIMATION_BUDGET {
            if frames.len() > 1 && !animates {
                info!("terminal does not support animations; showing first frame only");
            } else if frames.len() > 1 {
                warn!(
                    "animation ({} frames at {size}) exceeds 128 MiB budget; showing first frame only",
                    frames.len()
                );
            }
            return self.show_frame(frames[0].0, fit, area);
        }
        let colors = self.color_correction().conversion();
        let pictures: Vec<(Picture, i32)> = frames
            .iter()
            .map(|(frame, duration)| (picture(*frame, cell, cells, colors), gap(*duration)))
            .collect();
        let (first, first_gap) = &pictures[0];
        let loops = plays.map_or(NonZeroU32::MIN, |plays| plays.saturating_add(1));
        let transport = self.transport();
        let png = transport == Transport::Inline && updates.png && updates.png_edits;
        let span = cells.span;
        self.place_inline(
            span,
            first.placement,
            transport,
            |id, placing, objects, out| {
                for (index, (picture, frame_gap)) in pictures.iter().enumerate() {
                    picture.send(png, objects, |pixels| {
                        if index == 0 {
                            Transmit::new(id, pixels)
                                .display(placing.placement)
                                .quiet(Quiet::ErrorsOnly)
                                .framing(placing.framing)
                                .encode(out);
                        } else {
                            FrameEdit::new(id, pixels)
                                .gap(*frame_gap)
                                .quiet(Quiet::ErrorsOnly)
                                .framing(placing.framing)
                                .encode(out);
                        }
                    })?;
                }
                AnimationControl::new(id)
                    .frame_gap(NonZeroU32::MIN, *first_gap)
                    .quiet(Quiet::ErrorsOnly)
                    .framing(placing.framing)
                    .encode(out);
                AnimationControl::new(id)
                    .loops(loops)
                    .state(AnimationState::Running)
                    .quiet(Quiet::ErrorsOnly)
                    .framing(placing.framing)
                    .encode(out);
                Ok(())
            },
        )
    }

    /// Places an image inline at the cursor, as a command's output: makes room for the `span`
    /// of cells it covers below the cursor, writes the commands `transmit` gives for a new
    /// image, placed with `placement` at the start of that room, and waits for the terminal to
    /// take them: however long writing them takes, as over a slow link, and then for its
    /// answer. The cursor is left on the line after the image; below the screen, the text
    /// scrolls the image up to it. `transmit` stages pixel data through `transport`, which
    /// goes once the terminal has answered.
    ///
    /// Shown through placeholder text, the image is placed over its span with a virtual
    /// placement, and its text printed at the cursor once the terminal has it.
    fn place_inline(
        &mut self,
        span: GridSize,
        placement: Placement,
        transport: Transport,
        transmit: impl FnOnce(ImageId, Placing, &mut Stager, &mut Vec<u8>) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        let mut objects = Stager::new(transport, Box::new(SystemStore));
        // The row of the room made for the image; none for placeholder text.
        // Pictures go above cell backgrounds.
        let (span, anchor, placement) = if self.placeholders.through_text(0) {
            // Diacritics number at most so many rows of placeholder text.
            let span = GridSize::new(
                span.cols,
                span.rows.min(placeholder::MAX_DIACRITIC_VALUE + 1),
            );
            let placement = Placement::new()
                .id(PlacementId::ONE)
                .virtual_placement()
                .cells(u32::from(span.cols), u32::from(span.rows));
            (span, None, placement)
        } else {
            (span, Some(self.make_room(span.rows)?), placement)
        };
        let placing = Placing {
            placement,
            framing: self.framing,
        };
        let id = self.ids.allocate();
        let mut batch = self.batch();
        if let Some(anchor) = anchor {
            sequence::cursor_to(&mut batch, 0, anchor);
        }
        let answered = match transmit(id, placing, &mut objects, &mut batch) {
            Ok(()) => {
                self.framing
                    .write(&mut batch, sequence::query_device_attributes);
                self.fences.push_back(Fence::Image(id));
                self.submit_carrying(batch, Some(Fence::Image(id)))
                    .and_then(|()| self.wait_written(Fence::Image(id)))
                    .and_then(|()| {
                        self.wait_for_fence(Fence::Image(id), self.options.flush_timeout)
                    })
            }
            Err(error) => {
                self.terminal_mut().recycle(batch);
                Err(error)
            }
        };
        // The terminal unlinks what it read; this unlinks what it did not.
        objects.release(0..objects.mark());
        objects.finish();
        let refused = self
            .refused
            .iter()
            .position(|reply| reply.image == Some(id))
            .map(|index| self.refused.swap_remove(index));
        answered?;
        if let Some(reply) = refused {
            return Err(AppError::Graphics(reply));
        }
        let Some(anchor) = anchor else {
            let mut batch = self.batch();
            if let Some(writer) = placeholder::Writer::new(id, span.cols, span.rows) {
                print_placeholders(&writer, &mut batch);
            }
            return self.submit(batch);
        };
        // The line after the image; below the screen, newlines scroll the image up to it.
        let below = anchor.saturating_add(span.rows);
        let last = self.grid.rows.saturating_sub(1);
        let mut batch = self.batch();
        sequence::cursor_to(&mut batch, 0, below.min(last));
        batch.extend(std::iter::repeat_n(
            b'\n',
            usize::from(below.saturating_sub(last)),
        ));
        self.submit(batch)
    }
}

#[cfg(test)]
mod tests {
    use tgk_core::{AlphaMode, FrameBuffer};

    use super::*;

    const CELL: CellSize = CellSize::new(10, 20);

    #[test]
    fn pictures_larger_than_their_cells_are_shrunk_to_them_exactly() {
        let size = PixelSize::new(400, 100);
        let cells = image::fit(size, CELL, GridSize::new(20, 10), Fit::Shrink);
        assert_eq!(cells.cols, Some(20));
        assert_eq!(target(size, CELL, cells), PixelSize::new(200, 50));
        let mut frame = FrameBuffer::new(size, PixelFormat::Bgra8, AlphaMode::Premultiplied);
        frame.pixels_mut().fill(0xff);
        let picture = picture(frame.view(), CELL, cells, None);
        assert_eq!(picture.size, PixelSize::new(200, 50));
        assert!(picture.opaque);
        assert_eq!(
            picture.placement,
            Placement::new().id(PlacementId::ONE).keep_cursor(),
            "at its own size"
        );
        assert_eq!(cells.span, GridSize::new(20, 3), "the rows it covers");
        assert_eq!(picture.pixels.len(), 200 * 50 * 4);
    }

    #[test]
    fn smaller_pictures_are_enlarged_by_the_terminal() {
        let size = PixelSize::new(20, 10);
        let cells = image::fit(size, CELL, GridSize::new(20, 10), Fit::Contain);
        let mut frame = FrameBuffer::new(size, PixelFormat::Bgra8, AlphaMode::Premultiplied);
        frame.pixels_mut()[3] = 0x80;
        let picture = picture(frame.view(), CELL, cells, None);
        assert_eq!(picture.size, size);
        assert!(!picture.opaque);
        assert_eq!(picture.placement, placement_over(Some(20), None));
        // Natural size, fitting: as it is.
        let natural = image::fit(size, CELL, GridSize::new(20, 10), Fit::Shrink);
        assert_eq!(target(size, CELL, natural), size);
    }

    #[test]
    fn frame_times_follow_browsers() {
        assert_eq!(gap(Duration::ZERO), 100);
        assert_eq!(gap(Duration::from_millis(10)), 100);
        assert_eq!(gap(Duration::from_millis(40)), 40);
        assert_eq!(gap(Duration::from_secs(1_000_000_000)), i32::MAX);
    }
}
