//! Stored images and placements for a single terminal screen.

use std::sync::Arc;

/// How a placement is anchored on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Anchor {
    /// Anchored to a grid cell (row becomes negative after scrolling off the top).
    Cell {
        /// Zero-based column.
        col: u16,
        /// Zero-based row relative to the top of the screen.
        row: i32,
    },
    /// Virtual placement (`U=1`), rendered wherever matching Unicode placeholders appear.
    Virtual,
}

/// A single placement of a stored [`Image`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    pub(super) id: u32,
    pub(super) anchor: Anchor,
    /// Clamped source rectangle in image pixels: `[x, y, width, height]`.
    pub(super) source: [u32; 4],
    /// Clamped sub-cell pixel offset (`X`, `Y`).
    pub(super) offset: [u32; 2],
    /// Requested cell dimensions (`c`, `r`); `0` means derived from image size.
    pub(super) requested: [u32; 2],
    /// Effective covered cells `[cols, rows]`.
    pub(super) extent: [u32; 2],
    pub(super) z: i32,
    /// Monotonic creation sequence used to break stacking ties.
    pub(super) order: u64,
}

impl Placement {
    /// Returns the placement id (`p`), or `None` if anonymous.
    #[must_use]
    pub fn id(&self) -> Option<u32> {
        (self.id != 0).then_some(self.id)
    }

    /// Returns where this placement is anchored.
    #[must_use]
    pub fn anchor(&self) -> Anchor {
        self.anchor
    }

    /// Returns the clamped source rectangle in pixels as `(x, y, width, height)`.
    #[must_use]
    pub fn source(&self) -> (u32, u32, u32, u32) {
        let [x, y, width, height] = self.source;
        (x, y, width, height)
    }

    /// Returns the clamped sub-cell pixel offset as `(x, y)`.
    #[must_use]
    pub fn cell_offset(&self) -> (u32, u32) {
        let [x, y] = self.offset;
        (x, y)
    }

    /// Returns the covered cell area as `(cols, rows)`.
    #[must_use]
    pub fn cells(&self) -> (u32, u32) {
        let [cols, rows] = self.extent;
        (cols, rows)
    }

    /// Returns the stacking order (`z`); negative values draw behind text.
    #[must_use]
    pub fn z_index(&self) -> i32 {
        self.z
    }
}

/// An image stored in the modeled terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    /// Zero when uploaded without an id or number.
    pub(super) id: u32,
    pub(super) number: u32,
    pub(super) width: u32,
    pub(super) height: u32,
    /// Straight-alpha RGBA pixels of the displayed root frame, copy-on-write shared with
    /// synchronized snapshots.
    pub(super) rgba: Arc<Vec<u8>>,
    /// Additional animation frames (from frame 2 onward), each stored as a full RGBA canvas.
    pub(super) frames: Vec<Arc<Vec<u8>>>,
    pub(super) rgb: bool,
    pub(super) transient: bool,
    pub(super) version: u64,
    pub(super) placements: Vec<Placement>,
}

impl Image {
    /// Returns the image id (`i`), or `None` if uploaded without an id or number.
    #[must_use]
    pub fn id(&self) -> Option<u32> {
        (self.id != 0).then_some(self.id)
    }

    /// Returns the image number (`I`), if one was specified.
    #[must_use]
    pub fn number(&self) -> Option<u32> {
        (self.number != 0).then_some(self.number)
    }

    /// Returns the image width in pixels.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Returns the image height in pixels.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Returns row-major straight-alpha RGBA pixels (RGB uploads have alpha `255`).
    #[must_use]
    pub fn pixels(&self) -> &[u8] {
        &self.rgba
    }

    /// Returns the number of frames in the image (always at least 1 for the root frame).
    #[must_use]
    pub fn frame_count(&self) -> usize {
        1 + self.frames.len()
    }

    /// Returns the RGBA pixels of 1-based frame `number` (frame 1 is the root frame).
    #[must_use]
    pub fn frame(&self, number: usize) -> Option<&[u8]> {
        match number.checked_sub(2) {
            None => (number == 1).then(|| self.pixels()),
            Some(index) => self.frames.get(index).map(|frame| frame.as_slice()),
        }
    }

    pub(super) fn frame_mut(&mut self, number: usize) -> Option<&mut Vec<u8>> {
        let frame = match number.checked_sub(2) {
            None if number == 1 => Some(&mut self.rgba),
            None => None,
            Some(index) => self.frames.get_mut(index),
        };
        frame.map(Arc::make_mut)
    }

    /// Returns `true` if the image was originally uploaded as 24-bit RGB (`f=24`).
    #[must_use]
    pub fn is_rgb(&self) -> bool {
        self.rgb
    }

    /// Returns `true` if the image was flagged as transient (`N=1`).
    #[must_use]
    pub fn is_transient(&self) -> bool {
        self.transient
    }

    /// Returns how many times the displayed pixels have been written (1 for upload, +1 per change
    /// to the root frame).
    #[must_use]
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Returns all active placements for this image, oldest first.
    #[must_use]
    pub fn placements(&self) -> &[Placement] {
        &self.placements
    }

    /// Looks up a placement by its non-zero id.
    #[must_use]
    pub fn placement(&self, id: u32) -> Option<&Placement> {
        self.placements
            .iter()
            .find(|placement| placement.id == id && id != 0)
    }

    /// Resolves the virtual placement referenced by placeholder cells: matches `id` if non-zero,
    /// otherwise picks the lowest non-zero placement id or the oldest anonymous virtual placement.
    pub(super) fn virtual_placement(&self, id: u32) -> Option<&Placement> {
        let virtuals = self
            .placements
            .iter()
            .filter(|placement| placement.anchor == Anchor::Virtual);
        if id != 0 {
            return virtuals.clone().find(|placement| placement.id == id);
        }
        virtuals
            .clone()
            .filter(|placement| placement.id != 0)
            .min_by_key(|placement| placement.id)
            .or_else(|| virtuals.min_by_key(|placement| placement.order))
    }
}

/// Per-screen image table, kept in creation order (which defines stacking order at equal `z`).
/// Re-uploading an existing id preserves its slot.
#[derive(Debug, Clone, Default)]
pub(super) struct Store {
    pub(super) images: Vec<Image>,
    pub(super) next_order: u64,
}

impl Store {
    pub(super) fn find(&self, id: u32) -> Option<usize> {
        (id != 0)
            .then(|| self.images.iter().position(|image| image.id == id))
            .flatten()
    }

    pub(super) fn find_number(&self, number: u32) -> Option<usize> {
        (number != 0)
            .then(|| self.images.iter().rposition(|image| image.number == number))
            .flatten()
    }

    pub(super) fn lookup(&self, id: u32, number: u32) -> Option<usize> {
        if id != 0 {
            self.find(id)
        } else {
            self.find_number(number)
        }
    }

    /// Returns the lowest unused non-zero id, assigned to uploads that specify only an image number.
    pub(super) fn free_id(&self) -> u32 {
        let mut ids: Vec<u32> = self.images.iter().map(|image| image.id).collect();
        ids.sort_unstable();
        let mut candidate = 1;
        for id in ids {
            if id == candidate {
                candidate += 1;
            } else if id > candidate {
                break;
            }
        }
        candidate
    }

    pub(super) fn order(&mut self) -> u64 {
        self.next_order += 1;
        self.next_order
    }

    /// Removes placements matched by `remove` and drops any emptied images when `free` is set
    /// (or always for anonymous images, which can never be placed again).
    pub(super) fn remove_placements(
        &mut self,
        free: bool,
        mut remove: impl FnMut(u32, &Placement) -> bool,
    ) {
        self.images.retain_mut(|image| {
            let before = image.placements.len();
            let id = image.id;
            image.placements.retain(|placement| !remove(id, placement));
            let matched = image.placements.len() != before;
            !(matched
                && image.placements.is_empty()
                && (free || (image.id == 0 && image.number == 0)))
        });
    }

    pub(super) fn remove_unplaced(&mut self) -> usize {
        let before = self.images.len();
        self.images.retain(|image| !image.placements.is_empty());
        before - self.images.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(id: u32, number: u32, placements: &[u32]) -> Image {
        Image {
            id,
            number,
            width: 1,
            height: 1,
            rgba: Arc::new(vec![0; 4]),
            frames: Vec::new(),
            rgb: false,
            transient: false,
            version: 1,
            placements: placements
                .iter()
                .map(|&id| Placement {
                    id,
                    anchor: Anchor::Cell { col: 0, row: 0 },
                    source: [0, 0, 1, 1],
                    offset: [0, 0],
                    requested: [0, 0],
                    extent: [1, 1],
                    z: 0,
                    order: u64::from(id),
                })
                .collect(),
        }
    }

    #[test]
    fn finds_images_by_id_and_newest_number() {
        let store = Store {
            images: vec![image(4, 9, &[]), image(5, 9, &[]), image(6, 0, &[])],
            next_order: 0,
        };
        assert_eq!(store.find(5), Some(1));
        assert_eq!(store.find(0), None);
        assert_eq!(store.find_number(9), Some(1));
        assert_eq!(store.find_number(0), None);
        assert_eq!(store.lookup(6, 9), Some(2));
        assert_eq!(store.lookup(0, 9), Some(1));
    }

    #[test]
    fn free_ids_fill_gaps_from_one() {
        let mut store = Store::default();
        assert_eq!(store.free_id(), 1);
        store.images = vec![image(2, 0, &[]), image(1, 0, &[]), image(4, 0, &[])];
        assert_eq!(store.free_id(), 3);
        store.images.push(image(3, 0, &[]));
        assert_eq!(store.free_id(), 5);
    }

    #[test]
    fn removing_placements_frees_only_what_it_emptied() {
        let mut store = Store {
            images: vec![
                image(1, 0, &[1]),
                image(2, 0, &[1, 2]),
                image(3, 0, &[]),
                image(0, 0, &[1]),
            ],
            next_order: 0,
        };
        // Lowercase: placements go, images stay, except one that nothing could place again.
        store.remove_placements(false, |_, placement| placement.id == 1);
        let ids: Vec<u32> = store.images.iter().map(|image| image.id).collect();
        assert_eq!(ids, [1, 2, 3]);
        // Uppercase: image 2 loses its last placement and goes; image 3 was not touched.
        store.remove_placements(true, |id, _| id == 2);
        let ids: Vec<u32> = store.images.iter().map(|image| image.id).collect();
        assert_eq!(ids, [1, 3]);
        assert_eq!(store.remove_unplaced(), 2);
        assert_eq!(store.images.len(), 0);
    }

    #[test]
    fn placeholders_find_virtual_placements_by_id_or_rule() {
        let mut picture = image(1, 0, &[]);
        for (id, order) in [(0, 1), (7, 2), (3, 3), (0, 4)] {
            picture.placements.push(Placement {
                id,
                anchor: Anchor::Virtual,
                source: [0, 0, 1, 1],
                offset: [0, 0],
                requested: [0, 0],
                extent: [1, 1],
                z: 0,
                order,
            });
        }
        assert_eq!(picture.virtual_placement(7).map(|p| p.order), Some(2));
        assert_eq!(picture.virtual_placement(9).map(|p| p.order), None);
        assert_eq!(picture.virtual_placement(0).map(|p| p.order), Some(3));
        picture.placements.retain(|placement| placement.id == 0);
        assert_eq!(picture.virtual_placement(0).map(|p| p.order), Some(1));
    }
}
