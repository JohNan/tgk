//! Pooled frame buffers that mirror frames out of the shared-memory ring.
//!
//! Each pooled buffer tracks the union of damage rectangles since it was last filled (buffer-age
//! tracking, mirroring the host's ring slots) so only changed regions are copied from shared
//! memory. Frames are leased out as [`FrameHandle`]s and automatically return to the pool on drop.

use std::sync::{Arc, Mutex, PoisonError, Weak};

use tgk_core::{
    AlphaMode, FrameBuffer, FrameHandle, PixelFormat, PixelRect, PixelSize, Recycle, RegionScratch,
};

use crate::ring::BYTES_PER_PIXEL;

/// Pool capacity; frames arriving while all buffers are leased allocate a standalone buffer.
const MAX_BUFFERS: usize = 4;

/// Collapse a buffer's stale-rect list to its bounding box once it exceeds this count.
const MAX_RECTS: usize = 8;

#[derive(Debug, Clone, Default)]
struct Stale {
    rects: Vec<PixelRect>,
}

impl Stale {
    fn add(&mut self, rect: PixelRect) {
        if rect.is_empty() || self.rects.iter().any(|stale| stale.covers(rect)) {
            return;
        }
        self.rects.retain(|stale| !rect.covers(*stale));
        self.rects.push(rect);
        if self.rects.len() > MAX_RECTS {
            let bounds = self
                .rects
                .iter()
                .copied()
                .reduce(PixelRect::bounding_union)
                .unwrap_or(rect);
            self.rects.clear();
            self.rects.push(bounds);
        }
    }

    fn all(&mut self, size: PixelSize) {
        self.rects.clear();
        self.add(PixelRect::from_size(size));
    }
}

struct Entry {
    /// `None` while leased out to the caller.
    buffer: Option<FrameBuffer>,
    /// Size of the most recent frame (`stale` rects refer to this size). The underlying buffer
    /// may still hold an older size until it is reused.
    size: PixelSize,
    alpha: AlphaMode,
    stale: Stale,
    recycler: Arc<EntryRecycler>,
}

struct Pool {
    entries: Mutex<Vec<Entry>>,
}

struct EntryRecycler {
    index: usize,
    pool: Weak<Pool>,
}

impl Recycle for EntryRecycler {
    fn recycle(&self, buffer: FrameBuffer) {
        if let Some(pool) = self.pool.upgrade() {
            let mut entries = pool.entries.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = entries.get_mut(self.index) {
                entry.buffer = Some(buffer);
            }
        }
    }
}

/// Single-threaded producer side of the mirrored frame buffer pool.
pub(crate) struct Mirror {
    pool: Arc<Pool>,
    scratch: RegionScratch,
    /// Reused scratch storage swapped with the chosen pool entry's stale list to avoid allocating.
    stale: Stale,
}

impl std::fmt::Debug for Mirror {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mirror").finish_non_exhaustive()
    }
}

impl Mirror {
    pub(crate) fn new() -> Self {
        Self {
            pool: Arc::new(Pool {
                entries: Mutex::new(Vec::with_capacity(MAX_BUFFERS)),
            }),
            scratch: RegionScratch::default(),
            stale: Stale::default(),
        }
    }

    /// Produces a frame by copying only the regions stale in the selected buffer via
    /// `copy(rect, dest_pixels, dest_stride)`.
    pub(crate) fn frame<E>(
        &mut self,
        size: PixelSize,
        alpha: AlphaMode,
        damage: &[PixelRect],
        mut copy: impl FnMut(PixelRect, &mut [u8], usize) -> Result<(), E>,
    ) -> Result<FrameHandle, E> {
        let stride = size.width as usize * BYTES_PER_PIXEL;
        let stale = &mut self.stale;
        stale.rects.clear();
        let taken = {
            let mut entries = self
                .pool
                .entries
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for entry in entries.iter_mut() {
                if entry.size == size && entry.alpha == alpha {
                    for &rect in damage {
                        entry.stale.add(rect);
                    }
                } else {
                    entry.size = size;
                    entry.alpha = alpha;
                    entry.stale.all(size);
                }
            }
            if !entries.iter().any(|entry| entry.buffer.is_some()) && entries.len() < MAX_BUFFERS {
                let index = entries.len();
                let mut stale = Stale::default();
                stale.all(size);
                entries.push(Entry {
                    buffer: Some(FrameBuffer::default()),
                    size,
                    alpha,
                    stale,
                    recycler: Arc::new(EntryRecycler {
                        index,
                        pool: Arc::downgrade(&self.pool),
                    }),
                });
            }
            entries.iter_mut().find_map(|entry| {
                let buffer = entry.buffer.take()?;
                std::mem::swap(&mut entry.stale, stale);
                Some((buffer, Arc::clone(&entry.recycler)))
            })
        };
        let Some((mut buffer, recycler)) = taken else {
            // All pooled buffers are still in flight; fall back to an owned buffer for this frame.
            let mut buffer = FrameBuffer::new(size, PixelFormat::Bgra8, alpha);
            copy(PixelRect::from_size(size), buffer.pixels_mut(), stride)?;
            set_damage(&mut buffer, size, damage, &mut self.scratch);
            return Ok(FrameHandle::owned(buffer));
        };
        buffer.reset(size, PixelFormat::Bgra8, alpha);
        for &rect in &self.stale.rects {
            if let Err(error) = copy(rect, buffer.pixels_mut(), stride) {
                // Partial copies leave buffer contents inconsistent, so mark the whole buffer stale.
                self.restore(&recycler, buffer, size);
                return Err(error);
            }
        }
        set_damage(&mut buffer, size, damage, &mut self.scratch);
        Ok(FrameHandle::leased(buffer, recycler))
    }

    fn restore(&self, recycler: &EntryRecycler, buffer: FrameBuffer, size: PixelSize) {
        let mut entries = self
            .pool
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = entries.get_mut(recycler.index) {
            entry.buffer = Some(buffer);
            entry.stale.all(size);
        }
    }
}

fn set_damage(
    buffer: &mut FrameBuffer,
    size: PixelSize,
    damage: &[PixelRect],
    scratch: &mut RegionScratch,
) {
    let frame = PixelRect::from_size(size);
    buffer.damage_mut().set_rects(
        damage.iter().filter_map(|rect| rect.intersection(frame)),
        scratch,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy_from(
        size: PixelSize,
        value: u8,
        copied: &mut Vec<PixelRect>,
    ) -> impl FnMut(PixelRect, &mut [u8], usize) -> Result<(), ()> + '_ {
        move |rect, out: &mut [u8], stride| {
            assert!(rect.right() <= size.width && rect.bottom() <= size.height);
            for y in rect.y..rect.bottom() {
                let start = y as usize * stride + rect.x as usize * 4;
                out[start..start + rect.width as usize * 4].fill(value);
            }
            copied.push(rect);
            Ok(())
        }
    }

    #[test]
    fn buffers_copy_only_what_changed_since_they_were_filled() {
        let mut mirror = Mirror::new();
        let size = PixelSize::new(8, 8);
        let premultiplied = AlphaMode::Premultiplied;
        let whole = PixelRect::from_size(size);
        let mut copied = Vec::new();
        let first = mirror
            .frame(
                size,
                premultiplied,
                &[whole],
                copy_from(size, 1, &mut copied),
            )
            .unwrap();
        assert!(first.is_leased());
        assert_eq!(copied, [whole]);
        assert_eq!(first.view().row(7), [1; 32]);
        drop(first);
        // Once recycled, the buffer only needs the new frame's damaged region.
        copied.clear();
        let corner = PixelRect::new(0, 0, 2, 2);
        let second = mirror
            .frame(
                size,
                premultiplied,
                &[corner],
                copy_from(size, 2, &mut copied),
            )
            .unwrap();
        assert_eq!(copied, [corner]);
        assert_eq!(
            second.view().row(0)[..12],
            [2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1]
        );
        assert_eq!(second.damage().rects().collect::<Vec<_>>(), [corner]);
        // While `second` is leased, `third` allocates a new buffer and marks `second` stale on
        // `edge`, so reusing `second` next copies both `edge` and `corner`.
        copied.clear();
        let edge = PixelRect::new(6, 0, 2, 8);
        let third = mirror
            .frame(
                size,
                premultiplied,
                &[edge],
                copy_from(size, 3, &mut copied),
            )
            .unwrap();
        assert_eq!(copied, [whole]);
        drop(second);
        drop(third);
        copied.clear();
        let _fourth = mirror
            .frame(
                size,
                premultiplied,
                &[corner],
                copy_from(size, 4, &mut copied),
            )
            .unwrap();
        assert_eq!(copied, [edge, corner]);
    }

    #[test]
    fn a_new_size_or_alpha_fills_buffers_whole() {
        let mut mirror = Mirror::new();
        let mut copied = Vec::new();
        let small = PixelSize::new(4, 4);
        drop(
            mirror
                .frame(
                    small,
                    AlphaMode::Premultiplied,
                    &[],
                    copy_from(small, 1, &mut copied),
                )
                .unwrap(),
        );
        copied.clear();
        let large = PixelSize::new(6, 5);
        let frame = mirror
            .frame(
                large,
                AlphaMode::Premultiplied,
                &[PixelRect::new(0, 0, 1, 1)],
                copy_from(large, 1, &mut copied),
            )
            .unwrap();
        assert_eq!(copied, [PixelRect::from_size(large)]);
        assert_eq!(frame.size(), large);
        drop(frame);
        copied.clear();
        let frame = mirror
            .frame(
                large,
                AlphaMode::Straight,
                &[],
                copy_from(large, 1, &mut copied),
            )
            .unwrap();
        assert_eq!(copied, [PixelRect::from_size(large)]);
        assert_eq!(frame.view().alpha(), AlphaMode::Straight);
    }

    #[test]
    fn going_back_to_an_earlier_size_copies_only_that_size() {
        let mut mirror = Mirror::new();
        let mut copied = Vec::new();
        let small = PixelSize::new(4, 4);
        let large = PixelSize::new(6, 5);
        let mut frame = |size, copied: &mut Vec<PixelRect>| {
            let whole = [PixelRect::from_size(size)];
            mirror
                .frame(
                    size,
                    AlphaMode::Premultiplied,
                    &whole,
                    copy_from(size, 1, copied),
                )
                .unwrap()
        };
        let pair = (frame(small, &mut copied), frame(small, &mut copied));
        drop(pair);
        // One buffer grows and stays leased; the other sits out the larger size.
        let _leased = frame(large, &mut copied);
        copied.clear();
        let back = frame(small, &mut copied);
        assert_eq!(copied, [PixelRect::from_size(small)]);
        assert_eq!(back.size(), small);
    }

    #[test]
    fn frames_beyond_the_pool_are_owned_and_failures_leave_buffers_stale() {
        let mut mirror = Mirror::new();
        let size = PixelSize::new(2, 2);
        let mut copied = Vec::new();
        let frames: Vec<FrameHandle> = (0..=MAX_BUFFERS)
            .map(|_| {
                mirror
                    .frame(
                        size,
                        AlphaMode::Premultiplied,
                        &[],
                        copy_from(size, 1, &mut copied),
                    )
                    .unwrap()
            })
            .collect();
        assert_eq!(
            frames.iter().filter(|frame| frame.is_leased()).count(),
            MAX_BUFFERS
        );
        drop(frames);
        // A failed copy leaves the buffer completely stale for the next frame.
        let corner = [PixelRect::new(0, 0, 1, 1)];
        let failed: Result<FrameHandle, &str> =
            mirror.frame(size, AlphaMode::Premultiplied, &corner, |_, _, _| {
                Err("garbled")
            });
        assert!(failed.is_err());
        copied.clear();
        let _frame = mirror
            .frame(
                size,
                AlphaMode::Premultiplied,
                &[],
                copy_from(size, 1, &mut copied),
            )
            .unwrap();
        assert_eq!(copied, [PixelRect::from_size(size)]);
    }

    #[test]
    fn stale_lists_collapse_when_long() {
        let mut stale = Stale::default();
        for x in 0..=u32::try_from(MAX_RECTS).unwrap() {
            stale.add(PixelRect::new(x * 2, 0, 1, 1));
        }
        assert_eq!(stale.rects, [PixelRect::new(0, 0, 17, 1)]);
        stale.add(PixelRect::new(3, 0, 1, 1));
        assert_eq!(stale.rects.len(), 1);
        stale.add(PixelRect::new(0, 0, 20, 2));
        assert_eq!(stale.rects, [PixelRect::new(0, 0, 20, 2)]);
    }
}
