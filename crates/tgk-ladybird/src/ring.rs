//! Shared-memory frame ring (the only module in `tgk-ladybird` that uses `unsafe`).
//!
//! `tgk` creates the POSIX shared-memory object, maps it read-only, and sends its name to the
//! host, which maps it read-write to deliver frames. Because the host is a separate process that
//! could mutate shared memory concurrently, `tgk` never creates Rust references into the mapping;
//! instead it bounds-checks every offset and copies raw bytes into owned memory. A misbehaving
//! host can corrupt pixel data, but cannot cause memory unsafety in `tgk`.

#![allow(
    unsafe_code,
    reason = "reading shared memory requires mmap and raw pointer copies; see SAFETY comments"
)]

use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering};

use rustix::fs::Mode;
use rustix::mm::{self, MapFlags, ProtFlags};
use rustix::shm;
use tgk_core::{PixelRect, PixelSize};

use crate::protocol;

/// Bytes per BGRA pixel in a ring slot.
pub(crate) const BYTES_PER_PIXEL: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotError {
    NoSlot(u32),
    BadLayout,
    OutOfBounds,
}

impl fmt::Display for SlotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSlot(slot) => write!(f, "ring has no slot {slot}"),
            Self::BadLayout => f.write_str("frame rows do not fit in ring slot"),
            Self::OutOfBounds => f.write_str("copy rectangle is out of bounds"),
        }
    }
}

/// Read-only mapping of a POSIX shared-memory ring divided into fixed-size frame slots.
///
/// The shared-memory name is unlinked as soon as the host confirms it has mapped it, or on drop.
pub(crate) struct Ring {
    name: String,
    generation: u32,
    slots: u32,
    slot_len: usize,
    start: NonNull<u8>,
    len: usize,
    linked: bool,
}

// SAFETY: `Ring` owns its mapping exclusively and only reads from it via raw pointer copies; no
// field has thread affinity.
unsafe impl Send for Ring {}

impl fmt::Debug for Ring {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ring")
            .field("name", &self.name)
            .field("generation", &self.generation)
            .field("slots", &self.slots)
            .field("slot_len", &self.slot_len)
            .finish_non_exhaustive()
    }
}

/// Generates an unguessable base-36 shared-memory name that fits within macOS's 31-byte limit.
fn ring_name() -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u32(COUNTER.fetch_add(1, Ordering::Relaxed));
    let mut name = String::from("/tgkr");
    base36(u64::from(std::process::id()), &mut name);
    name.push('x');
    base36(hasher.finish(), &mut name);
    name
}

fn base36(mut value: u64, out: &mut String) {
    let mut digits = [0_u8; 13];
    let mut count = 0;
    loop {
        digits[count] = b"0123456789abcdefghijklmnopqrstuvwxyz"[(value % 36) as usize];
        count += 1;
        value /= 36;
        if value == 0 {
            break;
        }
    }
    out.extend(digits[..count].iter().rev().map(|&digit| char::from(digit)));
}

impl Ring {
    /// Creates a new user-private shared-memory ring of `slots * slot_len` bytes and maps it
    /// read-only.
    pub(crate) fn create(generation: u32, slots: u32, slot_len: usize) -> io::Result<Self> {
        let len = usize::try_from(slots)
            .ok()
            .and_then(|slots| slots.checked_mul(slot_len))
            .filter(|&len| len > 0 && isize::try_from(len).is_ok())
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let name = ring_name();
        let fd = shm::open(
            name.as_str(),
            shm::OFlags::CREATE | shm::OFlags::EXCL | shm::OFlags::RDWR,
            Mode::RUSR | Mode::WUSR,
        )?;
        let unlink_on_error = |error: io::Error| {
            let _ = shm::unlink(name.as_str());
            error
        };
        rustix::fs::ftruncate(&fd, len as u64)
            .map_err(io::Error::from)
            .map_err(unlink_on_error)?;
        // SAFETY: Passing a null address lets the OS pick an unused region. `len` is non-zero,
        // fits in `isize`, and matches the `ftruncate` size so every mapped page is backed.
        let start = unsafe {
            mm::mmap(
                std::ptr::null_mut(),
                len,
                ProtFlags::READ,
                MapFlags::SHARED,
                &fd,
                0,
            )
        }
        .map_err(io::Error::from)
        .map_err(unlink_on_error)?;
        let start = NonNull::new(start.cast::<u8>())
            .ok_or_else(|| unlink_on_error(io::Error::other("mmap returned a null mapping")))?;
        Ok(Self {
            name,
            generation,
            slots,
            slot_len,
            start,
            len,
            linked: true,
        })
    }

    pub(crate) fn generation(&self) -> u32 {
        self.generation
    }

    pub(crate) fn slot_len(&self) -> usize {
        self.slot_len
    }

    pub(crate) fn spec(&self) -> protocol::Ring {
        protocol::Ring {
            generation: self.generation,
            name: self.name.clone(),
            slots: self.slots,
            slot_len: self.slot_len as u64,
        }
    }

    /// Unlinks the shared-memory name once the host has mapped it so no other process can open it.
    pub(crate) fn unlink(&mut self) {
        if self.linked {
            self.linked = false;
            let _ = shm::unlink(self.name.as_str());
        }
    }

    /// Returns `true` if a `size` BGRA frame with row stride `stride` fits cleanly in a slot.
    pub(crate) fn holds(&self, size: PixelSize, stride: usize) -> bool {
        let row_len = (size.width as usize).checked_mul(BYTES_PER_PIXEL);
        let frame_len = stride.checked_mul(size.height as usize);
        matches!((row_len, frame_len), (Some(row), Some(frame)) if stride >= row && frame <= self.slot_len)
    }

    /// Copies `rect` from a `size` BGRA frame (row stride `stride`) in `slot` into `out` (row
    /// stride `out_stride`) at the same coordinates.
    pub(crate) fn copy_rect(
        &self,
        slot: u32,
        size: PixelSize,
        stride: usize,
        rect: PixelRect,
        out: &mut [u8],
        out_stride: usize,
    ) -> Result<(), SlotError> {
        if slot >= self.slots {
            return Err(SlotError::NoSlot(slot));
        }
        if !self.holds(size, stride) {
            return Err(SlotError::BadLayout);
        }
        if rect.right() > size.width || rect.bottom() > size.height {
            return Err(SlotError::OutOfBounds);
        }
        let span = rect.width as usize * BYTES_PER_PIXEL;
        let x = rect.x as usize * BYTES_PER_PIXEL;
        let base = slot as usize * self.slot_len;
        for y in rect.y..rect.bottom() {
            let from = base + y as usize * stride + x;
            let to = (y as usize)
                .checked_mul(out_stride)
                .and_then(|row| row.checked_add(x))
                .ok_or(SlotError::OutOfBounds)?;
            let out_row = to
                .checked_add(span)
                .and_then(|end| out.get_mut(to..end))
                .ok_or(SlotError::OutOfBounds)?;
            // Explicit bounds check directly guarding the raw copy below.
            if from + span > base + self.slot_len || from + span > self.len {
                return Err(SlotError::BadLayout);
            }
            // SAFETY: `from` is within `0..self.len` (checked above).
            let source = unsafe { self.start.as_ptr().add(from) };
            // SAFETY: `source..source + span` is inside the readable mapping owned by `self`, and
            // `out_row` is an owned slice of `span` bytes that cannot alias the mapping. No Rust
            // reference to the shared memory exists, so concurrent writes from the host can only
            // affect the copied byte values, not cause UB.
            unsafe { std::ptr::copy_nonoverlapping(source, out_row.as_mut_ptr(), span) };
        }
        Ok(())
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        self.unlink();
        // SAFETY: `start` and `len` came from `mmap` in `create`, no pointer into the mapping
        // outlives `self`, and `munmap` is called only once here.
        let _ = unsafe { mm::munmap(self.start.as_ptr().cast(), self.len) };
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::OwnedFd;

    use super::*;

    /// Writes `bytes` at `offset` via a separate writable mapping, since macOS does not support
    /// `write(2)` on POSIX shared-memory descriptors.
    fn write_as_host(ring: &Ring, offset: usize, bytes: &[u8]) {
        assert!(offset + bytes.len() <= ring.len);
        let fd: OwnedFd = shm::open(ring.name.as_str(), shm::OFlags::RDWR, Mode::empty()).unwrap();
        // SAFETY: Fresh mapping of the entire shared-memory object at an OS-chosen address.
        let start = unsafe {
            mm::mmap(
                std::ptr::null_mut(),
                ring.len,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::SHARED,
                &fd,
                0,
            )
        }
        .unwrap();
        // SAFETY: `offset..offset + bytes.len()` is within `0..ring.len` (asserted above).
        let target = unsafe { start.cast::<u8>().add(offset) };
        // SAFETY: `target` has room for `bytes.len()` bytes and cannot overlap `bytes`.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), target, bytes.len()) };
        // SAFETY: Unmaps the temporary mapping created above; no pointers into it remain.
        unsafe { mm::munmap(start, ring.len) }.unwrap();
    }

    #[test]
    fn names_are_short_and_distinct() {
        let names: Vec<String> = (0..100).map(|_| ring_name()).collect();
        for name in &names {
            assert!(name.len() <= 30, "{name}");
            assert!(name.starts_with("/tgkr"));
        }
        let mut unique = names.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), names.len());
        let mut text = String::new();
        base36(36 * 36 + 35, &mut text);
        assert_eq!(text, "10z");
    }

    #[test]
    fn rectangles_are_copied_from_slots() {
        let ring = Ring::create(3, 2, 64).unwrap();
        assert_eq!(ring.spec().slot_len, 64);
        assert_eq!(ring.generation(), 3);
        // Slot 1 holds a 2×2 frame with rows 16 bytes apart.
        let pixels: Vec<u8> = (0..32).collect();
        write_as_host(&ring, 64, &pixels);
        let mut out = [0xee_u8; 16];
        ring.copy_rect(
            1,
            PixelSize::new(2, 2),
            16,
            PixelRect::new(1, 0, 1, 2),
            &mut out,
            8,
        )
        .unwrap();
        assert_eq!(
            out,
            [
                0xee, 0xee, 0xee, 0xee, 4, 5, 6, 7, 0xee, 0xee, 0xee, 0xee, 20, 21, 22, 23
            ]
        );
    }

    #[test]
    fn frames_that_do_not_fit_are_refused() {
        let ring = Ring::create(1, 2, 64).unwrap();
        let mut out = [0_u8; 256];
        let size = PixelSize::new(4, 4);
        let all = PixelRect::new(0, 0, 4, 4);
        assert_eq!(
            ring.copy_rect(2, size, 16, all, &mut out, 16),
            Err(SlotError::NoSlot(2))
        );
        // Four rows of 16 bytes fill the slot; 17 apart they do not.
        assert!(ring.copy_rect(1, size, 16, all, &mut out, 16).is_ok());
        assert_eq!(
            ring.copy_rect(1, size, 17, all, &mut out, 16),
            Err(SlotError::BadLayout)
        );
        assert_eq!(
            ring.copy_rect(0, size, 12, all, &mut out, 16),
            Err(SlotError::BadLayout)
        );
        assert_eq!(
            ring.copy_rect(0, size, 16, PixelRect::new(2, 2, 3, 1), &mut out, 16),
            Err(SlotError::OutOfBounds)
        );
        assert_eq!(
            ring.copy_rect(0, size, 16, all, &mut out[..60], 16),
            Err(SlotError::OutOfBounds)
        );
        assert_eq!(
            ring.copy_rect(0, PixelSize::new(u32::MAX, 2), 16, all, &mut out, 16),
            Err(SlotError::BadLayout)
        );
    }

    #[test]
    fn names_are_unlinked_once() {
        let mut ring = Ring::create(1, 1, 16).unwrap();
        let name = ring.name.clone();
        assert!(shm::open(name.as_str(), shm::OFlags::RDONLY, Mode::empty()).is_ok());
        ring.unlink();
        assert!(shm::open(name.as_str(), shm::OFlags::RDONLY, Mode::empty()).is_err());
        ring.unlink();
        let dropped = Ring::create(1, 1, 16).unwrap();
        let name = dropped.name.clone();
        drop(dropped);
        assert!(shm::open(name.as_str(), shm::OFlags::RDONLY, Mode::empty()).is_err());
        assert!(Ring::create(1, 0, 16).is_err());
    }
}
