//! Color palettes for compact PNG encoding.
//!
//! Web pages, charts, and text use few distinct colors, so storing one palette index per pixel
//! represents them identically to 3- or 4-byte RGB/RGBA while compressing much better. [`Tally`]
//! counts and numbers colors across image bands, and [`Palette`] maps them into at most 256
//! entries: losslessly when they fit, or by merging the closest colors otherwise.

use std::sync::atomic::{AtomicBool, Ordering};

/// Maximum palette entries representable by one byte per pixel.
pub(crate) const ENTRIES: usize = 256;

/// Maximum distinct colors tracked exactly by [`Tally`]. Pages and charts stay well below this;
/// photos exceed it and fall back to [`Tally::bin`].
pub(crate) const MAX_COLORS: usize = 1 << 13;

/// Hash table capacity (twice [`MAX_COLORS`] to keep linear probe sequences short).
const SLOTS: usize = MAX_COLORS * 2;

/// High bits kept per RGB channel when binning colors.
const BIN_BITS: u32 = 5;

/// Number of bins used to group similar colors in an opaque image.
///
/// This is also the maximum number of local color IDs any image can have, since individually
/// counted colors are limited to fewer ([`MAX_COLORS`], checked by the assertion below).
const BINS: usize = 1 << (3 * BIN_BITS);
const _: () = assert!(MAX_COLORS <= BINS);

/// Sentinel marking an empty hash-table slot.
const FREE: u16 = u16::MAX;

/// Straight-alpha RGBA color packed as a little-endian `u32`.
type Color = u32;

/// Counts and assigns local IDs to distinct colors in an image (or one horizontal band).
#[derive(Debug, Clone)]
pub(crate) struct Tally {
    /// Open-addressing hash table mapping packed RGBA colors to local IDs.
    slots: Vec<(Color, u16)>,
    colors: Vec<Color>,
    counts: Vec<u32>,
    /// Per-bin sums of red, green, and blue values for computing bin means.
    sums: Vec<[u64; 3]>,
}

impl Tally {
    pub(crate) fn new() -> Self {
        Self {
            slots: vec![(0, FREE); SLOTS],
            colors: Vec::with_capacity(MAX_COLORS),
            counts: Vec::with_capacity(BINS),
            sums: Vec::with_capacity(BINS),
        }
    }

    fn clear(&mut self) {
        self.slots.fill((0, FREE));
        self.colors.clear();
        self.counts.clear();
    }

    /// Assigns a local ID to every pixel's color in `rows` (RGBA rows of uniform width) and writes
    /// the IDs to `ids`.
    ///
    /// Sets `overflow` and stops early if distinct colors exceed `most` or [`MAX_COLORS`], or if
    /// another band has already set `overflow`.
    pub(crate) fn number<'a>(
        &mut self,
        rows: impl Iterator<Item = &'a [u8]>,
        ids: &mut [u16],
        most: usize,
        overflow: &AtomicBool,
    ) {
        self.clear();
        let mut ids = ids.iter_mut();
        for row in rows {
            let pixels = row.as_chunks::<4>().0;
            let Some(first) = pixels.first() else {
                return;
            };
            if overflow.load(Ordering::Relaxed) {
                return;
            }
            // Adjacent pixels usually share a color, so look up and count each run once.
            let (mut color, mut id, mut run) = (!Color::from_le_bytes(*first), 0, 0);
            for (pixel, out) in pixels.iter().zip(&mut ids) {
                let next = Color::from_le_bytes(*pixel);
                if next != color {
                    if run > 0 {
                        self.counts[usize::from(id)] += run;
                    }
                    match self.id_of(next) {
                        Some(known) if usize::from(known) < most => id = known,
                        _ => {
                            overflow.store(true, Ordering::Relaxed);
                            return;
                        }
                    }
                    (color, run) = (next, 0);
                }
                run += 1;
                *out = id;
            }
            self.counts[usize::from(id)] += run;
        }
    }

    /// Returns the local ID for `color`, inserting it if new, or `None` if [`MAX_COLORS`] is
    /// reached.
    fn id_of(&mut self, color: Color) -> Option<u16> {
        let hash = color.wrapping_mul(0x9e37_79b1);
        let mut slot = (hash >> (32 - SLOTS.trailing_zeros())) as usize;
        loop {
            let (known, id) = self.slots[slot];
            if id == FREE {
                break;
            }
            if known == color {
                return Some(id);
            }
            slot = (slot + 1) % SLOTS;
        }
        if self.colors.len() == MAX_COLORS {
            return None;
        }
        let id = u16::try_from(self.colors.len()).ok()?;
        self.slots[slot] = (color, id);
        self.colors.push(color);
        self.counts.push(0);
        Some(id)
    }

    /// Fallback for opaque images with too many distinct colors: assigns each pixel the ID of its
    /// coarse RGB bin and accumulates per-bin channel sums.
    pub(crate) fn bin<'a>(&mut self, rows: impl Iterator<Item = &'a [u8]>, ids: &mut [u16]) {
        self.clear();
        self.counts.resize(BINS, 0);
        self.sums.clear();
        self.sums.resize(BINS, [0; 3]);
        let mut ids = ids.iter_mut();
        for row in rows {
            for (&[r, g, b, _], out) in row.as_chunks::<4>().0.iter().zip(&mut ids) {
                let high = |value: u8| u16::from(value >> (8 - BIN_BITS));
                let id = high(r) << (2 * BIN_BITS) | high(g) << BIN_BITS | high(b);
                self.counts[usize::from(id)] += 1;
                for (sum, value) in self.sums[usize::from(id)].iter_mut().zip([r, g, b]) {
                    *sum += u64::from(value);
                }
                *out = id;
            }
        }
    }

    /// Merges `other`'s bin counts and channel sums into `self`.
    fn add_bins(&mut self, other: &Self) {
        for (count, more) in self.counts.iter_mut().zip(&other.counts) {
            *count += more;
        }
        for (sums, more) in self.sums.iter_mut().zip(&other.sums) {
            for (sum, more) in sums.iter_mut().zip(more) {
                *sum += more;
            }
        }
    }
}

/// A distinct color (or bin average) to place in the palette, with its pixel count and local ID.
#[derive(Debug, Clone, Copy)]
struct Entry {
    channels: [u8; 4],
    count: u32,
    id: u16,
}

/// A range of [`Palette::entries`] that currently shares one palette slot.
#[derive(Debug, Clone, Copy)]
struct Group {
    start: usize,
    end: usize,
    /// Sum of weighted squared errors from representing the group by its mean color.
    error: f64,
    /// Channel with the highest variance, along with the group's weighted mean in that channel.
    channel: usize,
    mean: f64,
}

/// Palette of at most 256 RGBA colors representing an image.
#[derive(Debug, Clone)]
pub(crate) struct Palette {
    colors: Vec<[u8; 4]>,
    /// Mapping from each band's local color IDs to palette indices.
    tables: Vec<Vec<u8>>,
    exact: bool,
    /// Combined color tally across all bands.
    union: Tally,
    entries: Vec<Entry>,
    groups: Vec<Group>,
    indices: Vec<u8>,
}

impl Palette {
    pub(crate) fn new() -> Self {
        Self {
            colors: Vec::with_capacity(ENTRIES),
            tables: Vec::new(),
            exact: false,
            union: Tally::new(),
            entries: Vec::with_capacity(BINS),
            groups: Vec::with_capacity(ENTRIES),
            indices: Vec::with_capacity(BINS),
        }
    }

    /// Palette colors in index order.
    pub(crate) fn colors(&self) -> &[[u8; 4]] {
        &self.colors
    }

    /// Returns `true` if every pixel color in the image appears in the palette unchanged.
    pub(crate) fn is_exact(&self) -> bool {
        self.exact
    }

    /// Lookup table mapping `band`'s local color IDs to palette indices.
    pub(crate) fn table(&self, band: usize) -> &[u8] {
        &self.tables[band]
    }

    /// Empties the palette and ensures each of `bands` bands has a lookup table with enough room.
    pub(crate) fn start(&mut self, bands: usize) {
        self.colors.clear();
        self.entries.clear();
        while self.tables.len() < bands {
            self.tables.push(Vec::with_capacity(BINS));
        }
    }

    /// Builds a palette from colors [numbered](Tally::number) across `bands`.
    ///
    /// Returns `false` if the total distinct colors exceed [`MAX_COLORS`], or if they exceed 256
    /// and `merge` is `false`.
    pub(crate) fn fit<'a>(
        &mut self,
        bands: impl ExactSizeIterator<Item = &'a Tally> + Clone,
        merge: bool,
    ) -> bool {
        self.start(bands.len());
        self.union.clear();
        for (band, table) in bands.clone().zip(&mut self.tables) {
            table.clear();
            for (&color, &count) in band.colors.iter().zip(&band.counts) {
                let Some(id) = self.union.id_of(color) else {
                    return false;
                };
                self.union.counts[usize::from(id)] += count;
            }
        }
        let distinct = self.union.colors.len();
        self.exact = distinct <= ENTRIES;
        self.indices.clear();
        if self.exact {
            let colors = self.union.colors.iter();
            self.colors.extend(colors.map(|color| color.to_le_bytes()));
            self.indices
                .extend((0..distinct).map(|id| u8::try_from(id).unwrap_or(u8::MAX)));
        } else if merge {
            self.entries.extend(
                (0..)
                    .zip(self.union.colors.iter().zip(&self.union.counts))
                    .map(|(id, (color, &count))| Entry {
                        channels: color.to_le_bytes(),
                        count,
                        id,
                    }),
            );
            self.indices.resize(distinct, 0);
            self.merge();
        } else {
            return false;
        }
        for (band, table) in bands.zip(&mut self.tables) {
            for &color in &band.colors {
                // Every band color was inserted into `self.union` above.
                let id = self.union.id_of(color).unwrap_or(0);
                table.push(self.indices[usize::from(id)]);
            }
        }
        true
    }

    /// Builds a 256-color palette from colors [binned](Tally::bin) across `bands`.
    pub(crate) fn fit_bins<'a>(
        &mut self,
        mut bands: impl ExactSizeIterator<Item = &'a Tally> + Clone,
    ) {
        self.start(bands.len());
        self.exact = false;
        let count = bands.len();
        self.union.clear();
        if let Some(first) = bands.next() {
            self.union.counts.extend_from_slice(&first.counts);
            self.union.sums.clear();
            self.union.sums.extend_from_slice(&first.sums);
        }
        for band in bands {
            self.union.add_bins(band);
        }
        let bins = self.union.counts.iter().zip(&self.union.sums);
        self.entries
            .extend((0..).zip(bins).filter_map(|(id, (&count, sums))| {
                let pixels = u64::from(count.max(1));
                let mean = |sum: u64| u8::try_from((sum + pixels / 2) / pixels).unwrap_or(u8::MAX);
                (count > 0).then(|| Entry {
                    channels: [mean(sums[0]), mean(sums[1]), mean(sums[2]), u8::MAX],
                    count,
                    id,
                })
            }));
        self.indices.clear();
        self.indices.resize(BINS, 0);
        self.merge();
        for table in &mut self.tables[..count] {
            table.clear();
            table.extend_from_slice(&self.indices);
        }
    }

    /// Splits `entries` into at most 256 color groups via median cut, repeatedly splitting the
    /// group with the highest squared error, then assigns each group a palette entry.
    fn merge(&mut self) {
        self.groups.clear();
        self.groups
            .push(Group::of(&self.entries, 0, self.entries.len()));
        while self.groups.len() < ENTRIES {
            let worst = (0..self.groups.len())
                .max_by(|&a, &b| self.groups[a].error.total_cmp(&self.groups[b].error));
            let Some(worst) = worst.filter(|&worst| self.groups[worst].error > 0.0) else {
                break;
            };
            let group = self.groups[worst];
            let below = partition(&mut self.entries[group.start..group.end], |entry| {
                f64::from(entry.channels[group.channel]) <= group.mean
            });
            let middle = group.start + below;
            self.groups[worst] = Group::of(&self.entries, group.start, middle);
            self.groups
                .push(Group::of(&self.entries, middle, group.end));
        }
        for (index, group) in (0..=u8::MAX).zip(&self.groups) {
            let entries = &self.entries[group.start..group.end];
            self.colors.push(representative(entries));
            for entry in entries {
                self.indices[usize::from(entry.id)] = index;
            }
        }
    }
}

impl Group {
    fn of(entries: &[Entry], start: usize, end: usize) -> Self {
        let mut weight = 0.0;
        let (mut sums, mut squares) = ([0.0; 4], [0.0; 4]);
        for entry in &entries[start..end] {
            let count = f64::from(entry.count);
            weight += count;
            for channel in 0..4 {
                let value = f64::from(entry.channels[channel]);
                sums[channel] += count * value;
                squares[channel] += count * value * value;
            }
        }
        let weight = f64::max(weight, 1.0);
        let variance: [f64; 4] = std::array::from_fn(|channel| {
            squares[channel] - sums[channel] * sums[channel] / weight
        });
        let channel = (0..4)
            .max_by(|&a, &b| variance[a].total_cmp(&variance[b]))
            .unwrap_or(0);
        // A single-color group has zero error; guard against floating-point rounding noise.
        let single = end - start < 2;
        Self {
            start,
            end,
            error: if single { 0.0 } else { variance.iter().sum() },
            channel,
            mean: sums[channel] / weight,
        }
    }
}

/// Chooses the palette color for a group: uses the most frequent color verbatim if it covers at
/// least half of the group's pixels (keeping backgrounds and flat fills exact), and the weighted
/// mean otherwise.
fn representative(entries: &[Entry]) -> [u8; 4] {
    let total: u64 = entries.iter().map(|entry| u64::from(entry.count)).sum();
    let common = entries.iter().max_by_key(|entry| entry.count);
    if let Some(common) = common.filter(|common| u64::from(common.count) * 2 >= total) {
        return common.channels;
    }
    std::array::from_fn(|channel| {
        let sum: u64 = entries
            .iter()
            .map(|entry| u64::from(entry.count) * u64::from(entry.channels[channel]))
            .sum();
        u8::try_from((sum + total / 2) / total.max(1)).unwrap_or(u8::MAX)
    })
}

/// Moves entries matching `first` to the front of `entries` and returns how many matched.
fn partition(entries: &mut [Entry], first: impl Fn(&Entry) -> bool) -> usize {
    let mut count = 0;
    for index in 0..entries.len() {
        if first(&entries[index]) {
            entries.swap(index, count);
            count += 1;
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_rng::Rng;

    fn rgba(colors: &[[u8; 4]]) -> Vec<u8> {
        colors.concat()
    }

    /// Quantizes `pixels` across `bands` equal bands and returns the reconstructed colors and
    /// whether the palette was exact.
    fn shown(pixels: &[u8], bands: usize, merge: bool) -> Option<(Vec<[u8; 4]>, bool)> {
        let len = (pixels.len() / 4).div_ceil(bands) * 4;
        let mut tallies = vec![Tally::new(); bands];
        let mut ids = vec![0; pixels.len() / 4];
        let overflow = AtomicBool::new(false);
        for ((tally, part), ids) in tallies
            .iter_mut()
            .zip(pixels.chunks(len))
            .zip(ids.chunks_mut(len / 4))
        {
            tally.number([part].into_iter(), ids, MAX_COLORS, &overflow);
        }
        assert!(!overflow.into_inner());
        let mut palette = Palette::new();
        palette.fit(tallies.iter(), merge).then(|| {
            let shown = ids
                .chunks(len / 4)
                .enumerate()
                .flat_map(|(band, ids)| ids.iter().map(move |&id| (band, id)))
                .map(|(band, id)| {
                    palette.colors()[usize::from(palette.table(band)[usize::from(id)])]
                })
                .collect();
            (shown, palette.is_exact())
        })
    }

    #[test]
    fn up_to_256_colors_are_kept_exactly() {
        // Include translucent colors and colors unique to individual bands.
        let colors: Vec<[u8; 4]> = (0..=u8::MAX).map(|n| [n, n / 2, 255 - n, n | 1]).collect();
        let pixels = rgba(&colors.repeat(3));
        for bands in [1, 3, 5] {
            let (shown, exact) = shown(&pixels, bands, false).unwrap();
            assert!(exact);
            assert_eq!(rgba(&shown), pixels, "{bands} bands");
        }
        let more = [pixels, vec![1, 2, 3, 4]].concat();
        assert!(shown(&more, 2, false).is_none(), "257 do not fit");
        assert!(!shown(&more, 2, true).unwrap().1);
    }

    #[test]
    fn common_colors_survive_merging_and_the_rest_stay_close() {
        // Simulate a page: background, text, and a 2000-step blend ramp between them.
        let (paper, ink) = ([250, 248, 240, 255], [20, 24, 30, 255]);
        let mut colors = vec![paper; 50_000];
        colors.extend(vec![ink; 8_000]);
        let mut rng = Rng::new(5);
        for step in 0..2000_u32 {
            let blend = |from: u8, to: u8| {
                let mixed = (u32::from(from) * step + u32::from(to) * (2000 - step)) / 2000;
                u8::try_from(mixed).unwrap()
            };
            let noise = rng.next_u64().to_le_bytes()[0] & 3;
            colors.push([
                blend(paper[0], ink[0]) ^ noise,
                blend(paper[1], ink[1]),
                blend(paper[2], ink[2]),
                255,
            ]);
        }
        let (shown, exact) = shown(&rgba(&colors), 3, true).unwrap();
        assert!(!exact);
        assert!(shown[..50_000].iter().all(|&color| color == paper));
        assert!(shown[50_000..58_000].iter().all(|&color| color == ink));
        let worst = shown
            .iter()
            .flatten()
            .zip(colors.iter().flatten())
            .map(|(shown, color)| shown.abs_diff(*color))
            .max();
        assert!(worst <= Some(6), "{worst:?}");
    }

    #[test]
    fn photos_are_binned() {
        // Random noise so almost every pixel has a distinct color.
        let mut noise = vec![0; 4 * 60_000];
        Rng::new(9).fill(&mut noise);
        for pixel in noise.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
        let mut tallies = vec![Tally::new(); 2];
        let mut ids = vec![0; 60_000];
        let rows = || noise.chunks(400);
        let overflow = AtomicBool::new(false);
        tallies[0].number(rows(), &mut ids, MAX_COLORS, &overflow);
        assert!(overflow.into_inner(), "too many to tell apart");
        let (first, second) = ids.split_at_mut(30_000);
        tallies[0].bin(rows().take(300), first);
        tallies[1].bin(rows().skip(300), second);
        let mut palette = Palette::new();
        palette.fit_bins(tallies.iter());
        assert_eq!(palette.colors().len(), ENTRIES);
        assert!(!palette.is_exact());
        let error: f64 = noise
            .as_chunks::<4>()
            .0
            .iter()
            .zip(&ids)
            .map(|(pixel, &id)| {
                let shown = palette.colors()[usize::from(palette.table(0)[usize::from(id)])];
                (0..3)
                    .map(|channel| f64::from(shown[channel].abs_diff(pixel[channel])).powi(2))
                    .sum::<f64>()
            })
            .sum();
        // 256 colors spread across the RGB cube sit within ~20 levels of any color on average.
        let typical = (error / (3.0 * 60_000.0)).sqrt();
        assert!(typical < 20.0, "{typical}");
    }

    #[test]
    fn counting_stops_once_there_are_too_many_colors() {
        let row = rgba(&[[1; 4], [1; 4], [2; 4], [1; 4], [3; 4]]);
        let mut tally = Tally::new();
        let mut ids = [9; 10];
        let count = |tally: &mut Tally, ids: &mut [u16], most, overflow| {
            let overflow = AtomicBool::new(overflow);
            tally.number([&row[..], &row].into_iter(), ids, most, &overflow);
            overflow.into_inner()
        };
        assert!(!count(&mut tally, &mut ids, 3, false));
        assert_eq!(ids, [0, 0, 1, 0, 2, 0, 0, 1, 0, 2]);
        assert_eq!(tally.counts, [6, 2, 2]);
        assert!(count(&mut tally, &mut ids, 2, false));
        // Bail out immediately when another band has already overflowed.
        ids = [9; 10];
        assert!(count(&mut tally, &mut ids, 3, true));
        assert_eq!(ids, [9; 10]);
    }

    #[test]
    fn large_pictures_keep_their_background() {
        // 20 million white pixels across two bands plus a handful of other colors.
        let mut tally = Tally::new();
        let photo: Vec<u8> = (0..=u8::MAX)
            .flat_map(|n| [n, 255 - n, n / 2, 255])
            .collect();
        tally.bin([&photo[..]].into_iter(), &mut [0; 256]);
        let white = BINS - 1;
        tally.counts[white] = 10_000_000;
        tally.sums[white] = [2_550_000_000; 3];
        let mut palette = Palette::new();
        palette.fit_bins([&tally, &tally].into_iter());
        let shown = palette.colors()[usize::from(palette.table(1)[white])];
        assert_eq!(shown, [255; 4]);
    }

    #[test]
    fn a_palette_is_reused_without_leftovers() {
        let mut palette = Palette::new();
        let mut tally = Tally::new();
        for shade in [10, 200] {
            let pixels = rgba(&[[shade; 4], [shade + 1; 4]]);
            let mut ids = [0; 2];
            let overflow = AtomicBool::new(false);
            tally.number([&pixels[..]].into_iter(), &mut ids, 2, &overflow);
            assert!(!overflow.into_inner(), "two are allowed");
            assert_eq!(tally.counts, [1, 1]);
            assert!(palette.fit([&tally].into_iter(), true));
            assert_eq!(palette.colors(), [[shade; 4], [shade + 1; 4]]);
            assert_eq!(palette.table(0), [0, 1]);
        }
    }
}
