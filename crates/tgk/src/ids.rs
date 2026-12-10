//! Kitty graphics image ID allocation.
//!
//! `tgk` assigns explicit image IDs (`i=`) and avoids image numbers (`I=`), which accumulate in
//! Ghostty. IDs are allocated sequentially from a randomized base with a non-zero high byte:
//! this avoids low IDs commonly used by terminals and other tools, minimizes collisions between
//! concurrent `tgk` instances, and ensures every ID fits cleanly in a Unicode placeholder cell
//! (24 bits of foreground color plus one diacritic for the high byte).

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::ops::RangeInclusive;
use std::time::Instant;

use tgk_protocol::kitty::ImageId;

/// Range of Kitty image IDs allocated by `tgk` (all IDs with a non-zero high byte).
///
/// Deleting this range cleans up all `tgk` images without disturbing most other terminal apps.
pub const TGK_IDS: RangeInclusive<u32> = 0x0100_0000..=u32::MAX;

pub(crate) const FIRST_ID: ImageId = image_id(*TGK_IDS.start());
pub(crate) const LAST_ID: ImageId = image_id(*TGK_IDS.end());

const fn image_id(id: u32) -> ImageId {
    match ImageId::new(id) {
        Some(id) => id,
        None => panic!("image IDs must be non-zero"),
    }
}

/// Allocates sequential Kitty image IDs within [`TGK_IDS`] from a randomized starting point.
#[derive(Debug, Clone)]
pub(crate) struct IdAllocator {
    next: u32,
}

impl IdAllocator {
    pub(crate) fn new() -> Self {
        let random = RandomState::new().hash_one((std::process::id(), Instant::now()));
        Self::starting_at(u32::try_from(random >> 32).unwrap_or(0))
    }

    pub(crate) fn starting_at(base: u32) -> Self {
        Self {
            next: base.max(*TGK_IDS.start()),
        }
    }

    /// Returns the next ID, wrapping around to the start of [`TGK_IDS`] after `u32::MAX`.
    pub(crate) fn allocate(&mut self) -> ImageId {
        let id = self.next;
        self.next = id.checked_add(1).unwrap_or(*TGK_IDS.start());
        ImageId::new(id).expect("TGK_IDS never includes zero")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_sequential_with_a_high_byte() {
        let mut ids = IdAllocator::starting_at(0x0500_0000);
        assert_eq!(ids.allocate().get(), 0x0500_0000);
        assert_eq!(ids.allocate().get(), 0x0500_0001);
        let mut low = IdAllocator::starting_at(7);
        assert_eq!(low.allocate().get(), 0x0100_0000);
    }

    #[test]
    fn the_sequence_wraps_within_the_range() {
        let mut ids = IdAllocator::starting_at(u32::MAX);
        assert_eq!(ids.allocate().get(), u32::MAX);
        assert_eq!(ids.allocate().get(), 0x0100_0000);
    }

    #[test]
    fn random_bases_are_in_the_range() {
        for _ in 0..100 {
            assert!(TGK_IDS.contains(&IdAllocator::new().allocate().get()));
        }
    }
}
