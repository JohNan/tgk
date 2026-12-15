//! Overlay images drawn on top of a surface's changed regions, for terminals that cannot update
//! an existing image in place.
//!
//! Each overlay spans whole cells so the terminal displays it pixel-for-pixel like the base image
//! underneath. A new overlay is stacked above any it partially overlaps and replaces any it
//! completely covers.

use tgk_core::{CellSize, PixelRect};

/// Maximum number of overlays on a single surface. The next full image clears them all.
pub(super) const MOST_OVERLAYS: u8 = 32;

/// An overlay covering `rect` on a surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Overlay {
    /// Index into the surface's overlay IDs; higher indices stack on top.
    pub(super) index: usize,
    pub(super) rect: PixelRect,
}

/// Active and pending overlays stacked on top of a surface's base image.
#[derive(Debug, Clone)]
pub(super) struct Overlays {
    shown: Vec<Overlay>,
    /// Overlays staged by the current update before [`Overlays::commit`].
    laid: Vec<Overlay>,
}

impl Default for Overlays {
    fn default() -> Self {
        let room = || Vec::with_capacity(usize::from(MOST_OVERLAYS));
        Self {
            shown: room(),
            laid: room(),
        }
    }
}

impl Overlays {
    /// Stages an overlay for each rectangle in `rects`, choosing from `ids` available IDs.
    /// Returns `false` if there are not enough free IDs above existing overlapping overlays.
    pub(super) fn lay(&mut self, rects: impl Iterator<Item = PixelRect>, ids: usize) -> bool {
        self.laid.clear();
        for rect in rects {
            let others = || self.shown.iter().chain(&self.laid);
            let below =
                others().filter(|other| other.rect.intersects(rect) && !rect.covers(other.rect));
            let lowest = below.map(|other| other.index + 1).max().unwrap_or(0);
            let free = |index: &usize| others().all(|other| other.index != *index);
            let Some(index) = (lowest..ids).find(free) else {
                return false;
            };
            self.laid.push(Overlay { index, rect });
        }
        true
    }

    /// Returns the overlays staged by the last [`Overlays::lay`] call, in the same order as
    /// `rects`.
    pub(super) fn laid(&self) -> &[Overlay] {
        &self.laid
    }

    /// Returns the indices of existing overlays completely covered by the staged overlays.
    pub(super) fn replaced(&self) -> impl Iterator<Item = usize> + '_ {
        let replaced = self.shown.iter().filter(|shown| self.is_replaced(shown));
        replaced.map(|shown| shown.index)
    }

    fn is_replaced(&self, shown: &Overlay) -> bool {
        self.laid.iter().any(|laid| laid.rect.covers(shown.rect))
    }

    /// Commits the staged overlays as visible and drops any they replaced.
    pub(super) fn commit(&mut self) {
        let mut shown = std::mem::take(&mut self.shown);
        shown.retain(|shown| !self.is_replaced(shown));
        shown.append(&mut self.laid);
        self.shown = shown;
    }

    pub(super) fn is_empty(&self) -> bool {
        self.shown.is_empty()
    }

    /// Removes all visible overlays and returns their indices.
    pub(super) fn clear(&mut self) -> impl Iterator<Item = usize> + '_ {
        self.shown.drain(..).map(|shown| shown.index)
    }
}

/// Expands `rect` outward to whole-cell boundaries, in pixels.
pub(super) fn whole_cells(rect: PixelRect, cell: CellSize) -> PixelRect {
    let (width, height) = (cell.width_px.max(1), cell.height_px.max(1));
    let (x, y) = (rect.x / width * width, rect.y / height * height);
    let right = rect.right().next_multiple_of(width);
    let bottom = rect.bottom().next_multiple_of(height);
    PixelRect::new(x, y, right - x, bottom - y)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lay(overlays: &mut Overlays, rects: &[PixelRect]) -> Vec<usize> {
        assert!(overlays.lay(rects.iter().copied(), 4));
        overlays.laid().iter().map(|laid| laid.index).collect()
    }

    #[test]
    fn newer_pictures_are_above_those_they_touch() {
        let mut overlays = Overlays::default();
        let left = PixelRect::new(0, 0, 20, 10);
        let middle = PixelRect::new(10, 0, 20, 10);
        let right = PixelRect::new(25, 0, 20, 10);
        assert_eq!(lay(&mut overlays, &[left]), [0]);
        overlays.commit();
        // Two overlays in one update: middle overlaps left, and right overlaps middle.
        assert_eq!(lay(&mut overlays, &[middle, right]), [1, 2]);
        assert_eq!(overlays.replaced().count(), 0);
        overlays.commit();
        // One overlay covering all three replaces them (slot 3 is free while 0..=2 are still
        // shown).
        assert_eq!(lay(&mut overlays, &[PixelRect::new(0, 0, 50, 10)]), [3]);
        assert_eq!(overlays.replaced().collect::<Vec<_>>(), [0, 1, 2]);
        overlays.commit();
        // Replacing the same area again alternates between two slots.
        assert_eq!(lay(&mut overlays, &[PixelRect::new(0, 0, 50, 10)]), [0]);
        overlays.commit();
        // A non-overlapping overlay elsewhere takes the next free slot.
        assert_eq!(lay(&mut overlays, &[PixelRect::new(0, 90, 5, 5)]), [1]);
        overlays.commit();
        assert!(!overlays.is_empty());
        assert_eq!(overlays.clear().collect::<Vec<_>>(), [0, 1]);
        assert!(overlays.is_empty());
    }

    #[test]
    fn there_are_only_so_many() {
        let mut overlays = Overlays::default();
        let at = |x: u32| PixelRect::new(x * 5, 0, 8, 8);
        for index in 0..4 {
            assert_eq!(lay(&mut overlays, &[at(index)]).len(), 1);
            overlays.commit();
        }
        // A fifth overlapping overlay would need a slot above index 3, which does not exist.
        assert!(!overlays.lay([at(4)].into_iter(), 4));
    }

    #[test]
    fn rectangles_grow_to_whole_cells() {
        let cell = CellSize::new(8, 16);
        let grown = |x, y, width, height| whole_cells(PixelRect::new(x, y, width, height), cell);
        assert_eq!(grown(3, 5, 2, 2), PixelRect::new(0, 0, 8, 16));
        assert_eq!(grown(7, 15, 2, 2), PixelRect::new(0, 0, 16, 32));
        assert_eq!(grown(8, 16, 8, 16), PixelRect::new(8, 16, 8, 16));
    }
}
