//! Frame buffers, views, handles, and buffer pools.
//!
//! A frame is a 2D pixel grid in a single [`PixelFormat`] and [`AlphaMode`], with rows spaced
//! `stride` bytes apart, paired with a damage [`Region`] describing what changed since the
//! previous frame.
//!
//! Renderers draw into a [`FrameBuffer`] and wrap it in a [`FrameHandle`] before handing it off
//! to the presentation engine. Handles can either own their buffer or lease it from a
//! [`FramePool`]; dropping a leased handle automatically returns the buffer to the pool so
//! steady-state rendering avoids allocations. Consumers read pixels through [`FrameView`].
//!
//! ```
//! use tgk_core::{AlphaMode, FramePool, PixelFormat, PixelRect, PixelSize};
//!
//! let pool = FramePool::new(3);
//! let mut buffer = pool.take();
//! buffer.reset(PixelSize::new(4, 2), PixelFormat::Bgra8, AlphaMode::Premultiplied);
//! buffer.pixels_mut().fill(0xff);
//! buffer.damage_mut().set_rect(PixelRect::new(0, 0, 4, 2));
//! let frame = pool.lease(buffer);
//! assert_eq!(frame.view().row(1), [0xff; 16]);
//! drop(frame); // returned to the pool
//! assert_eq!(pool.free(), 1);
//! ```

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use crate::geometry::{PixelRect, PixelSize};
use crate::kernel;
use crate::pixel::{AlphaMode, PixelFormat};
use crate::region::Region;

/// Errors returned when a frame's dimensions or stride do not match its pixel buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FrameError {
    /// The row stride is smaller than a single row of pixels.
    StrideTooShort {
        /// Row stride in bytes.
        stride: usize,
        /// Minimum bytes required for one row of pixels.
        row_len: usize,
    },
    /// The pixel buffer does not match the required byte length.
    BufferTooShort {
        /// Actual buffer length in bytes.
        len: usize,
        /// Required length in bytes.
        needed: usize,
    },
    /// The frame's byte size overflows `usize`.
    TooLarge,
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StrideTooShort { stride, row_len } => write!(
                f,
                "row stride ({stride} bytes) is smaller than row width ({row_len} bytes)"
            ),
            Self::BufferTooShort { len, needed } => write!(
                f,
                "pixel buffer is {len} bytes, but frame requires {needed} bytes"
            ),
            Self::TooLarge => f.write_str("frame size overflows addressable memory"),
        }
    }
}

impl std::error::Error for FrameError {}

fn row_len(width: u32, format: PixelFormat) -> Result<usize, FrameError> {
    usize::try_from(width)
        .ok()
        .and_then(|width| width.checked_mul(format.bytes_per_pixel()))
        .ok_or(FrameError::TooLarge)
}

/// Computes the byte span covered by `height` rows: every row except the last includes full
/// stride padding.
fn span_len(row_len: usize, stride: usize, height: u32) -> Result<usize, FrameError> {
    if stride < row_len {
        return Err(FrameError::StrideTooShort { stride, row_len });
    }
    match usize::try_from(height).map_err(|_| FrameError::TooLarge)? {
        0 => Ok(0),
        rows => (rows - 1)
            .checked_mul(stride)
            .and_then(|before_last| before_last.checked_add(row_len))
            .ok_or(FrameError::TooLarge),
    }
}

/// A borrowed, read-only view over a frame's pixels.
///
/// Rows are spaced `stride` bytes apart and contain `width` pixels in `format`; any padding
/// bytes after a row's pixels are ignored. Construction validates that the underlying slice
/// covers all rows, so [`FrameView::row`] and [`FrameView::span`] never overflow on in-bounds
/// coordinates.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FrameView<'a> {
    pixels: &'a [u8],
    size: PixelSize,
    stride: usize,
    format: PixelFormat,
    alpha: AlphaMode,
}

impl<'a> FrameView<'a> {
    /// Creates a view over `pixels` with explicit row `stride` in bytes.
    ///
    /// # Errors
    ///
    /// Returns [`FrameError::StrideTooShort`] if `stride` is smaller than one row,
    /// [`FrameError::BufferTooShort`] if `pixels` cannot cover all rows, or
    /// [`FrameError::TooLarge`] if the size overflows `usize`.
    pub fn new(
        pixels: &'a [u8],
        size: PixelSize,
        stride: usize,
        format: PixelFormat,
        alpha: AlphaMode,
    ) -> Result<Self, FrameError> {
        let needed = span_len(row_len(size.width, format)?, stride, size.height)?;
        if pixels.len() < needed {
            return Err(FrameError::BufferTooShort {
                len: pixels.len(),
                needed,
            });
        }
        Ok(Self {
            pixels,
            size,
            stride,
            format,
            alpha,
        })
    }

    /// Creates a view over tightly packed rows (no inter-row padding).
    ///
    /// # Errors
    ///
    /// Returns [`FrameError::BufferTooShort`] if `pixels` is too short, or
    /// [`FrameError::TooLarge`] if the size overflows `usize`.
    pub fn packed(
        pixels: &'a [u8],
        size: PixelSize,
        format: PixelFormat,
        alpha: AlphaMode,
    ) -> Result<Self, FrameError> {
        let stride = row_len(size.width, format)?;
        Self::new(pixels, size, stride, format, alpha)
    }

    /// Frame dimensions in pixels.
    #[must_use]
    pub fn size(&self) -> PixelSize {
        self.size
    }

    /// Byte distance between the start of consecutive rows.
    #[must_use]
    pub fn stride(&self) -> usize {
        self.stride
    }

    /// Pixel channel layout and color space.
    #[must_use]
    pub fn format(&self) -> PixelFormat {
        self.format
    }

    /// How alpha is represented in the pixel data.
    #[must_use]
    pub fn alpha(&self) -> AlphaMode {
        self.alpha
    }

    /// Returns the pixel bytes of row `y` (excluding trailing stride padding).
    ///
    /// # Panics
    ///
    /// Panics if `y >= self.size().height`.
    #[must_use]
    pub fn row(&self, y: u32) -> &'a [u8] {
        self.span(y, 0, self.size.width)
    }

    /// Converts the frame into tightly packed straight-alpha RGBA8 bytes.
    ///
    /// Also returns a boolean indicating whether every pixel is fully opaque.
    #[must_use]
    pub fn to_straight_rgba(&self) -> (Vec<u8>, bool) {
        let row_len = self.size.width as usize * 4;
        let mut rgba = vec![0; row_len * self.size.height as usize];
        let mut opaque = true;
        if row_len > 0 {
            for (y, row) in (0..self.size.height).zip(rgba.chunks_exact_mut(row_len)) {
                opaque &= kernel::to_straight_rgba(self.row(y), self.format, self.alpha, row);
            }
        }
        (rgba, opaque)
    }

    /// Returns the bytes for `width` pixels in row `y` starting at column `x`.
    ///
    /// # Panics
    ///
    /// Panics if the span falls outside the frame bounds.
    #[must_use]
    pub fn span(&self, y: u32, x: u32, width: u32) -> &'a [u8] {
        assert!(
            y < self.size.height
                && x.checked_add(width)
                    .is_some_and(|end| end <= self.size.width),
            "span of {width} pixels at ({x}, {y}) is outside {} frame",
            self.size
        );
        let bpp = self.format.bytes_per_pixel();
        // Bounds were validated at construction, so these offsets cannot overflow.
        let start = y as usize * self.stride + x as usize * bpp;
        &self.pixels[start..start + width as usize * bpp]
    }

    /// Returns a rectangle covering the entire frame from `(0, 0)`.
    #[must_use]
    pub fn rect(&self) -> PixelRect {
        PixelRect::from_size(self.size)
    }
}

impl fmt::Debug for FrameView<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameView")
            .field("size", &self.size)
            .field("stride", &self.stride)
            .field("format", &self.format)
            .field("alpha", &self.alpha)
            .finish_non_exhaustive()
    }
}

/// Owned pixel storage, format metadata, and damage region for a rendered frame.
///
/// Rows are always tightly packed (`stride == width * bytes_per_pixel`). Call
/// [`FrameBuffer::reset`] to resize or change format while reusing the existing allocation.
pub struct FrameBuffer {
    pixels: Vec<u8>,
    size: PixelSize,
    format: PixelFormat,
    alpha: AlphaMode,
    damage: Region,
}

impl Default for FrameBuffer {
    /// Creates an empty, unallocated buffer with no damage.
    fn default() -> Self {
        Self {
            pixels: Vec::new(),
            size: PixelSize::default(),
            format: PixelFormat::Bgra8,
            alpha: AlphaMode::Premultiplied,
            damage: Region::new(),
        }
    }
}

impl FrameBuffer {
    /// Allocates a zero-filled buffer for `size` pixels in `format` and `alpha`, with empty damage.
    ///
    /// # Panics
    ///
    /// Panics if the frame size overflows `usize`.
    #[must_use]
    pub fn new(size: PixelSize, format: PixelFormat, alpha: AlphaMode) -> Self {
        let len = packed_len(size, format).expect("frame size overflows addressable memory");
        // Use vec![0; len] so the OS can hand back zeroed pages directly for large frames.
        Self {
            pixels: vec![0; len],
            size,
            format,
            alpha,
            damage: Region::new(),
        }
    }

    /// Wraps an existing tightly packed pixel buffer.
    ///
    /// # Errors
    ///
    /// Returns [`FrameError::BufferTooShort`] if `pixels.len()` does not match the expected byte
    /// count, or [`FrameError::TooLarge`] if the size overflows `usize`.
    pub fn from_pixels(
        pixels: Vec<u8>,
        size: PixelSize,
        format: PixelFormat,
        alpha: AlphaMode,
    ) -> Result<Self, FrameError> {
        let needed = packed_len(size, format)?;
        if pixels.len() != needed {
            return Err(FrameError::BufferTooShort {
                len: pixels.len(),
                needed,
            });
        }
        Ok(Self {
            pixels,
            size,
            format,
            alpha,
            damage: Region::new(),
        })
    }

    /// Resizes the buffer and updates its format while reusing its existing allocation when
    /// possible.
    ///
    /// Existing bytes are retained where they fit and newly added bytes are zeroed, so callers
    /// should repaint every pixel covered by the damage region. Clears the damage region.
    ///
    /// # Panics
    ///
    /// Panics if the frame size overflows `usize`.
    pub fn reset(&mut self, size: PixelSize, format: PixelFormat, alpha: AlphaMode) {
        let len = packed_len(size, format).expect("frame size overflows addressable memory");
        self.pixels.resize(len, 0);
        self.size = size;
        self.format = format;
        self.alpha = alpha;
        self.damage.clear();
    }

    /// Frame dimensions in pixels.
    #[must_use]
    pub fn size(&self) -> PixelSize {
        self.size
    }

    /// Pixel channel layout and color space.
    #[must_use]
    pub fn format(&self) -> PixelFormat {
        self.format
    }

    /// How alpha is represented in the pixel data.
    #[must_use]
    pub fn alpha(&self) -> AlphaMode {
        self.alpha
    }

    /// Row stride in bytes (equal to `width * bytes_per_pixel` since rows are packed).
    #[must_use]
    pub fn stride(&self) -> usize {
        self.size.width as usize * self.format.bytes_per_pixel()
    }

    /// Read-only access to the packed pixel bytes.
    #[must_use]
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// Mutable access to the packed pixel bytes.
    pub fn pixels_mut(&mut self) -> &mut [u8] {
        &mut self.pixels
    }

    /// Mutable access to the pixel bytes of row `y`.
    ///
    /// # Panics
    ///
    /// Panics if `y >= self.size().height`.
    pub fn row_mut(&mut self, y: u32) -> &mut [u8] {
        assert!(
            y < self.size.height,
            "row {y} is out of bounds for {} frame",
            self.size
        );
        let stride = self.stride();
        let start = y as usize * stride;
        &mut self.pixels[start..start + stride]
    }

    /// Region of pixels that may have changed since the previous frame.
    #[must_use]
    pub fn damage(&self) -> &Region {
        &self.damage
    }

    /// Mutable reference to the frame's damage region.
    pub fn damage_mut(&mut self) -> &mut Region {
        &mut self.damage
    }

    /// Borrows a read-only [`FrameView`] of this buffer.
    #[must_use]
    pub fn view(&self) -> FrameView<'_> {
        FrameView {
            pixels: &self.pixels,
            size: self.size,
            stride: self.stride(),
            format: self.format,
            alpha: self.alpha,
        }
    }
}

impl fmt::Debug for FrameBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameBuffer")
            .field("size", &self.size)
            .field("format", &self.format)
            .field("alpha", &self.alpha)
            .field("damage", &self.damage)
            .finish_non_exhaustive()
    }
}

fn packed_len(size: PixelSize, format: PixelFormat) -> Result<usize, FrameError> {
    let row = row_len(size.width, format)?;
    span_len(row, row, size.height)
}

/// Callback interface for reclaiming leased [`FrameBuffer`] instances on drop.
///
/// Implemented by buffer pools such as [`FramePool`] or a renderer's ring buffer.
pub trait Recycle: Send + Sync {
    /// Reclaims `buffer` after its [`FrameHandle`] has been dropped.
    fn recycle(&self, buffer: FrameBuffer);
}

/// A rendered frame passed from a renderer to the presentation engine.
///
/// A handle either owns its [`FrameBuffer`] or leases it from a [`Recycle`] implementation.
/// Dropping a leased handle automatically returns the buffer to its pool so renderers can
/// reuse memory without starving. `FrameHandle` is `Send + Sync`.
pub struct FrameHandle {
    buffer: FrameBuffer,
    recycler: Option<Arc<dyn Recycle>>,
}

impl FrameHandle {
    /// Creates an owned handle that frees `buffer` when dropped.
    #[must_use]
    pub fn owned(buffer: FrameBuffer) -> Self {
        Self {
            buffer,
            recycler: None,
        }
    }

    /// Creates a leased handle that returns `buffer` to `recycler` when dropped.
    #[must_use]
    pub fn leased(buffer: FrameBuffer, recycler: Arc<dyn Recycle>) -> Self {
        Self {
            buffer,
            recycler: Some(recycler),
        }
    }

    /// Borrows a read-only view of the frame's pixels.
    #[must_use]
    pub fn view(&self) -> FrameView<'_> {
        self.buffer.view()
    }

    /// Frame dimensions in pixels.
    #[must_use]
    pub fn size(&self) -> PixelSize {
        self.buffer.size
    }

    /// Region of pixels that may have changed since the previous frame.
    #[must_use]
    pub fn damage(&self) -> &Region {
        &self.buffer.damage
    }

    /// Returns `true` if dropping this handle recycles the buffer back to a pool.
    #[must_use]
    pub fn is_leased(&self) -> bool {
        self.recycler.is_some()
    }
}

impl Drop for FrameHandle {
    fn drop(&mut self) {
        if let Some(recycler) = self.recycler.take() {
            recycler.recycle(std::mem::take(&mut self.buffer));
        }
    }
}

impl fmt::Debug for FrameHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameHandle")
            .field("buffer", &self.buffer)
            .field("leased", &self.is_leased())
            .finish_non_exhaustive()
    }
}

/// A thread-safe pool of reusable [`FrameBuffer`] instances.
///
/// Call [`FramePool::take`] to acquire a recycled buffer (or a fresh empty one if none are
/// available), draw into it, and wrap it via [`FramePool::lease`]. When the leased
/// [`FrameHandle`] is dropped, the buffer is cleared of damage and returned to the pool up to
/// its configured capacity limit. Cloning a `FramePool` shares the same underlying pool.
#[derive(Clone)]
pub struct FramePool {
    shared: Arc<Pool>,
}

struct Pool {
    free: Mutex<Vec<FrameBuffer>>,
    limit: usize,
}

impl Recycle for Pool {
    fn recycle(&self, mut buffer: FrameBuffer) {
        buffer.damage.clear();
        let mut free = self.free.lock().unwrap_or_else(PoisonError::into_inner);
        if free.len() < self.limit {
            free.push(buffer);
        }
    }
}

impl FramePool {
    /// Creates an empty pool that retains at most `limit` idle buffers.
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            shared: Arc::new(Pool {
                free: Mutex::new(Vec::with_capacity(limit)),
                limit,
            }),
        }
    }

    /// Returns a recycled buffer if available, or an empty [`FrameBuffer`] otherwise.
    #[must_use]
    pub fn take(&self) -> FrameBuffer {
        self.try_take().unwrap_or_default()
    }

    /// Returns a recycled buffer if one is waiting in the pool.
    #[must_use]
    pub fn try_take(&self) -> Option<FrameBuffer> {
        self.shared
            .free
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop()
    }

    /// Wraps `buffer` in a leased [`FrameHandle`] tied to this pool.
    #[must_use]
    pub fn lease(&self, buffer: FrameBuffer) -> FrameHandle {
        let recycler: Arc<dyn Recycle> = self.shared.clone();
        FrameHandle::leased(buffer, recycler)
    }

    /// Returns the number of idle buffers currently stored in the pool.
    #[must_use]
    pub fn free(&self) -> usize {
        self.shared
            .free
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

impl fmt::Debug for FramePool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FramePool")
            .field("free", &self.free())
            .field("limit", &self.shared.limit)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BGRA: PixelFormat = PixelFormat::Bgra8;
    const PREMULTIPLIED: AlphaMode = AlphaMode::Premultiplied;

    #[test]
    fn views_check_that_rows_fit() {
        let pixels = [0_u8; 40];
        let size = PixelSize::new(2, 3);
        // Rows of 8 bytes, 16 apart: 16 + 16 + 8 bytes.
        let view = FrameView::new(&pixels, size, 16, BGRA, PREMULTIPLIED).unwrap();
        assert_eq!((view.size(), view.stride()), (size, 16));
        assert_eq!(view.row(2).len(), 8);
        assert_eq!(
            FrameView::new(&pixels[..39], size, 16, BGRA, PREMULTIPLIED),
            Err(FrameError::BufferTooShort {
                len: 39,
                needed: 40
            })
        );
        assert_eq!(
            FrameView::new(&pixels, size, 7, BGRA, PREMULTIPLIED),
            Err(FrameError::StrideTooShort {
                stride: 7,
                row_len: 8
            })
        );
        let empty = FrameView::packed(&[], PixelSize::new(5, 0), BGRA, PREMULTIPLIED).unwrap();
        assert_eq!(empty.rect(), PixelRect::new(0, 0, 5, 0));
        assert_eq!(
            FrameView::packed(&[], PixelSize::new(u32::MAX, u32::MAX), BGRA, PREMULTIPLIED),
            Err(FrameError::TooLarge)
        );
    }

    #[test]
    fn rows_and_spans_skip_the_padding() {
        let pixels: Vec<u8> = (0..24).collect();
        let view = FrameView::new(
            &pixels,
            PixelSize::new(2, 2),
            12,
            PixelFormat::Rgb8,
            PREMULTIPLIED,
        )
        .unwrap();
        assert_eq!(view.row(0), [0, 1, 2, 3, 4, 5]);
        assert_eq!(view.row(1), [12, 13, 14, 15, 16, 17]);
        assert_eq!(view.span(1, 1, 1), [15, 16, 17]);
        assert_eq!(view.span(0, 2, 0), []);
    }

    #[test]
    #[should_panic(expected = "is outside 2×2 frame")]
    fn spans_outside_the_frame_panic() {
        let pixels = [0; 16];
        let view = FrameView::packed(&pixels, PixelSize::new(2, 2), BGRA, PREMULTIPLIED).unwrap();
        let _ = view.span(0, 1, 2);
    }

    #[test]
    fn buffers_reset_keeping_memory() {
        let mut buffer = FrameBuffer::new(PixelSize::new(4, 4), BGRA, PREMULTIPLIED);
        assert_eq!(buffer.pixels().len(), 64);
        buffer.row_mut(3).fill(7);
        buffer.damage_mut().set_rect(PixelRect::new(0, 0, 4, 4));
        let capacity = buffer.pixels.capacity();
        buffer.reset(PixelSize::new(2, 2), PixelFormat::Rgb8, AlphaMode::Straight);
        assert_eq!(buffer.pixels().len(), 12);
        assert_eq!(buffer.stride(), 6);
        assert!(buffer.damage().is_empty());
        assert_eq!(buffer.pixels.capacity(), capacity);
        let view = buffer.view();
        assert_eq!(
            (view.format(), view.alpha()),
            (PixelFormat::Rgb8, AlphaMode::Straight)
        );
        assert_eq!(
            FrameBuffer::from_pixels(
                vec![0; 11],
                PixelSize::new(2, 2),
                PixelFormat::Rgb8,
                PREMULTIPLIED
            )
            .unwrap_err(),
            FrameError::BufferTooShort {
                len: 11,
                needed: 12
            }
        );
    }

    #[test]
    fn leased_frames_return_to_their_pool() {
        let pool = FramePool::new(2);
        assert!(pool.try_take().is_none());
        let frames: Vec<FrameHandle> = (0..3)
            .map(|_| {
                let mut buffer = pool.take();
                buffer.reset(PixelSize::new(1, 1), BGRA, PREMULTIPLIED);
                buffer.damage_mut().set_rect(PixelRect::new(0, 0, 1, 1));
                pool.lease(buffer)
            })
            .collect();
        assert!(frames.iter().all(FrameHandle::is_leased));
        assert_eq!(pool.free(), 0);
        drop(frames);
        // The pool keeps two of the three, without their damage.
        assert_eq!(pool.free(), 2);
        let buffer = pool.take();
        assert_eq!(buffer.size(), PixelSize::new(1, 1));
        assert!(buffer.damage().is_empty());

        let owned = FrameHandle::owned(buffer);
        assert!(!owned.is_leased());
        drop(owned);
        assert_eq!(pool.free(), 1);
    }

    #[test]
    fn frames_cross_threads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<FrameHandle>();
        assert_send_sync::<FramePool>();
        assert_send_sync::<FrameBuffer>();
    }
}
