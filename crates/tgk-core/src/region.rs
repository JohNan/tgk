//! 2D pixel regions represented as disjoint y-x banded rectangles.

use std::fmt;

use crate::geometry::{PixelPoint, PixelRect};

/// A set of pixels stored as a canonical list of disjoint rectangles.
///
/// Rectangles are maintained in *y-x banded* form (the same representation used by X11 and
/// pixman):
///
/// - Rectangles are ordered by top edge, then left edge.
/// - Rectangles sharing a top edge form a *band* and share the same bottom edge.
/// - Bands never overlap, and rectangles within a band neither overlap nor touch.
/// - Vertically adjacent bands never share identical horizontal spans (they merge into one band).
///
/// Because this form is canonical, two regions cover the exact same pixel set if and only if
/// they compare equal.
///
/// ```
/// use tgk_core::{PixelRect, Region};
///
/// let mut damage = Region::from(PixelRect::new(0, 0, 100, 50));
/// damage = damage.union(&Region::from(PixelRect::new(100, 0, 20, 50)));
/// // Adjacent rectangles of equal height merge into one.
/// assert_eq!(damage.rects().collect::<Vec<_>>(), [PixelRect::new(0, 0, 120, 50)]);
/// assert_eq!(damage.area(), 6000);
/// ```
#[derive(Clone, PartialEq, Eq, Hash, Default)]
pub struct Region {
    rects: Vec<Edges>,
}

/// Reusable scratch buffers for allocation-free [`Region::set_rects`] and
/// [`Region::simplify_into`] calls.
#[derive(Debug, Clone, Default)]
pub struct RegionScratch {
    pending: Vec<Edges>,
    edges: Vec<u32>,
    active: Vec<Edges>,
    spans: Vec<Span>,
    bands: Vec<Band>,
    spare: Vec<Vec<Span>>,
    joined: Vec<Span>,
}

fn reserve_total<T>(buffer: &mut Vec<T>, len: usize) {
    buffer.reserve(len.saturating_sub(buffer.len()));
}

/// Non-empty rectangle stored as half-open edges (`left..right`, `top..bottom`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Edges {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

impl Edges {
    fn of(rect: PixelRect) -> Option<Self> {
        (!rect.is_empty()).then(|| Self {
            left: rect.x,
            top: rect.y,
            right: rect.right(),
            bottom: rect.bottom(),
        })
    }

    fn to_rect(self) -> PixelRect {
        PixelRect::new(
            self.left,
            self.top,
            self.right - self.left,
            self.bottom - self.top,
        )
    }

    fn area(self) -> u64 {
        u64::from(self.right - self.left) * u64::from(self.bottom - self.top)
    }
}

/// Horizontal extent `left..right` within a band.
type Span = (u32, u32);

impl Region {
    /// Creates an empty region.
    #[must_use]
    pub const fn new() -> Self {
        Self { rects: Vec::new() }
    }

    /// Builds a region covering the union of `rects`.
    #[must_use]
    pub fn from_rects<I: IntoIterator<Item = PixelRect>>(rects: I) -> Self {
        let mut region = Self::new();
        region.set_rects(rects, &mut RegionScratch::default());
        region
    }

    /// Replaces this region with a single rectangle while keeping its buffer capacity.
    pub fn set_rect(&mut self, rect: PixelRect) {
        self.rects.clear();
        self.rects.extend(Edges::of(rect));
    }

    /// Ensures space for at least `rects` rectangles without reallocating.
    ///
    /// Note that [`Region::set_rects`] with `n` input rectangles can produce at most
    /// `(2n - 1) * n` banded rectangles in the worst case.
    pub fn reserve(&mut self, rects: usize) {
        reserve_total(&mut self.rects, rects);
    }

    /// Reserves capacity in `self` and `scratch` so [`Region::set_rects`] and
    /// [`Region::simplify_into`] do not allocate.
    ///
    /// Makes room for up to `rects` rectangles in `set_rects` and for simplifying the result with
    /// `simplify_into`. `bands` is the maximum number of horizontal bands their edges can form.
    pub fn reserve_for(&mut self, rects: usize, bands: usize, scratch: &mut RegionScratch) {
        self.reserve(bands * rects);
        reserve_total(&mut scratch.pending, rects);
        reserve_total(&mut scratch.edges, rects * 2);
        reserve_total(&mut scratch.active, rects);
        reserve_total(&mut scratch.spans, rects);
        reserve_total(&mut scratch.joined, rects);
        reserve_total(&mut scratch.bands, rects);
        reserve_total(&mut scratch.spare, rects);
        while scratch.bands.len() + scratch.spare.len() < bands {
            scratch.spare.push(Vec::new());
        }
        let used = scratch.bands.iter_mut().map(|band| &mut band.spans);
        for spans in used.chain(&mut scratch.spare) {
            reserve_total(spans, rects);
        }
    }

    /// Replaces this region with the union of `rects`, reusing `self` and `scratch` allocations.
    ///
    /// Once both buffers have grown to accommodate the workload's shape, subsequent calls perform
    /// zero heap allocations, making this suitable for per-frame damage computation.
    ///
    /// ```
    /// use tgk_core::{PixelRect, Region, RegionScratch};
    ///
    /// let mut scratch = RegionScratch::default();
    /// let mut damage = Region::new();
    /// damage.set_rects([PixelRect::new(0, 0, 8, 8), PixelRect::new(4, 4, 8, 8)], &mut scratch);
    /// assert_eq!(damage.area(), 112);
    /// ```
    pub fn set_rects<I: IntoIterator<Item = PixelRect>>(
        &mut self,
        rects: I,
        scratch: &mut RegionScratch,
    ) {
        let RegionScratch {
            pending,
            edges,
            active,
            spans,
            ..
        } = scratch;
        pending.clear();
        pending.extend(rects.into_iter().filter_map(Edges::of));
        self.rects.clear();
        if pending.len() <= 1 {
            self.rects.extend_from_slice(pending);
            return;
        }
        // Sweep across horizontal slabs between consecutive y-edges, tracking active rectangles.
        edges.clear();
        edges.extend(pending.iter().flat_map(|r| [r.top, r.bottom]));
        edges.sort_unstable();
        edges.dedup();
        pending.sort_unstable_by_key(|r| r.top);
        active.clear();
        let mut storage = std::mem::take(&mut self.rects);
        storage.reserve((edges.len() - 1) * pending.len());
        let mut builder = Builder::reusing(storage);
        let mut next = 0;
        for slab in edges.windows(2) {
            let (top, bottom) = (slab[0], slab[1]);
            active.retain(|r| r.bottom > top);
            while next < pending.len() && pending[next].top <= top {
                active.push(pending[next]);
                next += 1;
            }
            spans.clear();
            spans.extend(active.iter().map(|r| (r.left, r.right)));
            spans.sort_unstable();
            merge_sorted_spans(spans);
            builder.push_band(top, bottom, spans);
        }
        *self = builder.finish();
    }

    /// Returns `true` if the region contains no pixels.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rects.is_empty()
    }

    /// Returns the number of disjoint rectangles in the region.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rects.len()
    }

    /// Iterates over the region's non-empty, disjoint rectangles in y-x banded order.
    pub fn rects(&self) -> impl ExactSizeIterator<Item = PixelRect> + '_ {
        self.rects.iter().map(|edges| edges.to_rect())
    }

    /// Returns the tightest bounding rectangle enclosing the region, or `None` if empty.
    #[must_use]
    pub fn bounds(&self) -> Option<PixelRect> {
        let first = self.rects.first()?;
        let last = self.rects.last()?;
        let left = self.rects.iter().map(|r| r.left).min()?;
        let right = self.rects.iter().map(|r| r.right).max()?;
        Some(PixelRect::new(
            left,
            first.top,
            right - left,
            last.bottom - first.top,
        ))
    }

    /// Returns the total number of pixels covered by the region.
    #[must_use]
    pub fn area(&self) -> u64 {
        self.rects.iter().map(|r| r.area()).sum()
    }

    /// Returns `true` if `point` lies inside the region.
    #[must_use]
    pub fn contains(&self, point: PixelPoint) -> bool {
        self.rects.iter().any(|r| {
            point.y >= r.top && point.y < r.bottom && point.x >= r.left && point.x < r.right
        })
    }

    /// Returns a new region containing pixels in either `self` or `other`.
    #[must_use]
    pub fn union(&self, other: &Self) -> Self {
        combine(&self.rects, &other.rects, |a, b| a || b)
    }

    /// Returns a new region containing pixels in both `self` and `other`.
    #[must_use]
    pub fn intersection(&self, other: &Self) -> Self {
        combine(&self.rects, &other.rects, |a, b| a && b)
    }

    /// Returns a new region containing pixels in `self` that are not in `other`.
    #[must_use]
    pub fn difference(&self, other: &Self) -> Self {
        combine(&self.rects, &other.rects, |a, b| a && !b)
    }

    /// Clips the region to `rect`.
    #[must_use]
    pub fn clip(&self, rect: PixelRect) -> Self {
        self.intersection(&Self::from(rect))
    }

    /// Adds `rect` to this region in place.
    pub fn add(&mut self, rect: PixelRect) {
        if !rect.is_empty() {
            *self = self.union(&Self::from(rect));
        }
    }

    /// Removes all pixels from this region while keeping its allocated capacity.
    pub fn clear(&mut self) {
        self.rects.clear();
    }

    /// Simplifies the region to at most `max_rects` rectangles (clamped to at least 1) that
    /// still cover every pixel of `self`.
    ///
    /// Repeatedly merges adjacent spans or bands, picking the merge that adds the fewest extra
    /// pixels per rectangle eliminated. Passing `max_rects <= 1` yields the bounding box.
    #[must_use]
    pub fn simplify(&self, max_rects: usize) -> Self {
        let mut simple = Self::new();
        self.simplify_into(max_rects, &mut simple, &mut RegionScratch::default());
        simple
    }

    /// Same as [`Region::simplify`], writing the result into `out` and reusing `scratch` to avoid
    /// allocations once warmed up.
    pub fn simplify_into(&self, max_rects: usize, out: &mut Self, scratch: &mut RegionScratch) {
        let max_rects = max_rects.max(1);
        out.rects.clear();
        if self.rects.len() <= max_rects {
            out.rects.extend_from_slice(&self.rects);
            return;
        }
        if max_rects == 1 {
            out.rects.extend(self.bounds().and_then(Edges::of));
            return;
        }
        let RegionScratch {
            bands,
            spare,
            joined,
            ..
        } = scratch;
        // No span list can exceed the input rectangle count, so pre-reserving avoids reallocations.
        joined.clear();
        joined.reserve(self.rects.len());
        let mut bands = Bands { bands, spare };
        bands.fill(&self.rects);
        while bands.rect_count() > max_rects {
            let Some(merge) = bands.cheapest_merge(joined) else {
                break;
            };
            bands.apply(merge, joined);
            bands.join_equal_neighbors();
        }
        let mut builder = Builder::reusing(std::mem::take(&mut out.rects));
        for band in bands.bands.iter() {
            builder.push_band(band.top, band.bottom, &band.spans);
        }
        *out = builder.finish();
    }
}

impl From<PixelRect> for Region {
    fn from(rect: PixelRect) -> Self {
        Self {
            rects: Edges::of(rect).into_iter().collect(),
        }
    }
}

impl FromIterator<PixelRect> for Region {
    fn from_iter<I: IntoIterator<Item = PixelRect>>(rects: I) -> Self {
        Self::from_rects(rects)
    }
}

impl fmt::Debug for Region {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.rects()).finish()
    }
}

/// Groups a canonical rectangle list into `(top, bottom, band_rects)` bands.
fn bands(rects: &[Edges]) -> impl Iterator<Item = (u32, u32, &[Edges])> {
    rects
        .chunk_by(|a, b| a.top == b.top)
        .map(|band| (band[0].top, band[0].bottom, band))
}

/// Boolean set combination of two canonical regions. `keep(false, false)` must be `false`.
fn combine(a: &[Edges], b: &[Edges], keep: impl Fn(bool, bool) -> bool) -> Region {
    let mut lhs = Sweep::new(bands(a).collect());
    let mut rhs = Sweep::new(bands(b).collect());
    let Some(mut y) = min_option(lhs.start(), rhs.start()) else {
        return Region::new();
    };
    let mut builder = Builder::default();
    let mut spans = Vec::new();
    loop {
        lhs.skip_to(y);
        rhs.skip_to(y);
        let Some(next) = min_option(lhs.boundary(y), rhs.boundary(y)) else {
            break;
        };
        let (in_lhs, in_rhs) = (lhs.covering(y), rhs.covering(y));
        if !in_lhs.is_empty() || !in_rhs.is_empty() {
            spans.clear();
            combine_spans(in_lhs, in_rhs, &keep, &mut spans);
            builder.push_band(y, next, &spans);
        }
        y = next;
    }
    builder.finish()
}

fn min_option(first: Option<u32>, second: Option<u32>) -> Option<u32> {
    match (first, second) {
        (Some(first), Some(second)) => Some(first.min(second)),
        (value, None) | (None, value) => value,
    }
}

struct Sweep<'a> {
    bands: Vec<(u32, u32, &'a [Edges])>,
    next: usize,
}

impl<'a> Sweep<'a> {
    fn new(bands: Vec<(u32, u32, &'a [Edges])>) -> Self {
        Self { bands, next: 0 }
    }

    fn start(&self) -> Option<u32> {
        self.bands.first().map(|band| band.0)
    }

    fn skip_to(&mut self, y: u32) {
        while self.bands.get(self.next).is_some_and(|band| band.1 <= y) {
            self.next += 1;
        }
    }

    /// Next y-boundary for this region: the bottom of the band covering `y`, or the top of the
    /// next band below `y`.
    fn boundary(&self, y: u32) -> Option<u32> {
        let &(top, bottom, _) = self.bands.get(self.next)?;
        Some(if top <= y { bottom } else { top })
    }

    fn covering(&self, y: u32) -> &'a [Edges] {
        match self.bands.get(self.next) {
            Some(&(top, _, rects)) if top <= y => rects,
            _ => &[],
        }
    }
}

fn combine_spans(a: &[Edges], b: &[Edges], keep: impl Fn(bool, bool) -> bool, out: &mut Vec<Span>) {
    let (mut lhs, mut rhs) = (a.iter().peekable(), b.iter().peekable());
    let Some(mut x) = min_option(lhs.peek().map(|r| r.left), rhs.peek().map(|r| r.left)) else {
        return;
    };
    let boundary = |span: Option<&&Edges>, x: u32| {
        span.map(|span| {
            if span.left <= x {
                span.right
            } else {
                span.left
            }
        })
    };
    loop {
        while lhs.next_if(|span| span.right <= x).is_some() {}
        while rhs.next_if(|span| span.right <= x).is_some() {}
        let Some(next) = min_option(boundary(lhs.peek(), x), boundary(rhs.peek(), x)) else {
            return;
        };
        let in_lhs = lhs.peek().is_some_and(|span| span.left <= x);
        let in_rhs = rhs.peek().is_some_and(|span| span.left <= x);
        if keep(in_lhs, in_rhs) {
            match out.last_mut() {
                Some(last) if last.1 == x => last.1 = next,
                _ => out.push((x, next)),
            }
        }
        x = next;
    }
}

fn merge_sorted_spans(spans: &mut Vec<Span>) {
    let mut merged = 0;
    for k in 0..spans.len() {
        let (left, right) = spans[k];
        if merged > 0 && left <= spans[merged - 1].1 {
            spans[merged - 1].1 = spans[merged - 1].1.max(right);
        } else {
            spans[merged] = (left, right);
            merged += 1;
        }
    }
    spans.truncate(merged);
}

/// Builds a canonical region top-to-bottom, coalescing vertically adjacent bands with identical
/// spans.
#[derive(Default)]
struct Builder {
    rects: Vec<Edges>,
    last_band: usize,
}

impl Builder {
    fn reusing(mut rects: Vec<Edges>) -> Self {
        rects.clear();
        Self {
            rects,
            last_band: 0,
        }
    }

    /// Appends band `top..bottom` with sorted, disjoint, non-touching `spans` below all prior
    /// bands.
    fn push_band(&mut self, top: u32, bottom: u32, spans: &[Span]) {
        if spans.is_empty() || top >= bottom {
            return;
        }
        let last = &mut self.rects[self.last_band..];
        let joins = last.first().is_some_and(|first| first.bottom == top)
            && last.len() == spans.len()
            && last
                .iter()
                .zip(spans)
                .all(|(rect, &(left, right))| rect.left == left && rect.right == right);
        if joins {
            for rect in last {
                rect.bottom = bottom;
            }
            return;
        }
        self.last_band = self.rects.len();
        self.rects.extend(spans.iter().map(|&(left, right)| Edges {
            left,
            top,
            right,
            bottom,
        }));
    }

    fn finish(self) -> Region {
        let region = Region { rects: self.rects };
        debug_assert!(is_canonical(&region.rects), "{region:?}");
        region
    }
}

fn is_canonical(rects: &[Edges]) -> bool {
    // Runs in debug builds on the frame hot path, so avoid allocations.
    let well_formed = rects.iter().all(|r| r.left < r.right && r.top < r.bottom);
    let bands_sound = bands(rects).all(|(_, bottom, band)| {
        band.iter().all(|r| r.bottom == bottom) && band.windows(2).all(|w| w[0].right < w[1].left)
    });
    let bands_ordered = bands(rects)
        .zip(bands(rects).skip(1))
        .all(|(upper, lower)| {
            let same_spans = upper.2.len() == lower.2.len()
                && upper
                    .2
                    .iter()
                    .zip(lower.2)
                    .all(|(a, b)| a.left == b.left && a.right == b.right);
            upper.1 <= lower.0 && !(upper.1 == lower.0 && same_spans)
        });
    well_formed && bands_sound && bands_ordered
}

struct Bands<'a> {
    bands: &'a mut Vec<Band>,
    spare: &'a mut Vec<Vec<Span>>,
}

#[derive(Debug, Clone)]
struct Band {
    top: u32,
    bottom: u32,
    spans: Vec<Span>,
}

impl Band {
    fn height(&self) -> u64 {
        u64::from(self.bottom - self.top)
    }

    fn width(&self) -> u64 {
        width(&self.spans)
    }
}

#[derive(Debug, Clone, Copy)]
enum Merge {
    /// Fill the horizontal gap between `span` and `span + 1` in `band`.
    Spans { band: usize, span: usize },
    /// Merge `band` and `band + 1` into one band with the union of their spans.
    Bands { band: usize },
    /// Collapse `band` and `band + 1` into a single bounding rectangle.
    Bounds { band: usize },
}

impl Bands<'_> {
    fn fill(&mut self, rects: &[Edges]) {
        while let Some(band) = self.bands.pop() {
            self.recycle(band);
        }
        self.bands.reserve(rects.len());
        self.spare.reserve(rects.len());
        for (top, bottom, band) in bands(rects) {
            let mut spans = self.spare.pop().unwrap_or_default();
            spans.reserve(rects.len());
            spans.extend(band.iter().map(|r| (r.left, r.right)));
            self.bands.push(Band { top, bottom, spans });
        }
    }

    fn recycle(&mut self, band: Band) {
        let mut spans = band.spans;
        spans.clear();
        self.spare.push(spans);
    }

    fn rect_count(&self) -> usize {
        self.bands.iter().map(|band| band.spans.len()).sum()
    }

    /// Finds the merge that adds the fewest pixels per eliminated rectangle.
    fn cheapest_merge(&self, joined: &mut Vec<Span>) -> Option<Merge> {
        let mut best: Option<(Merge, u64, u64)> = None;
        let mut consider = |merge: Merge, added: u64, saved: usize| {
            let saved = saved as u64;
            if saved == 0 {
                return;
            }
            // Compare added / saved < best_added / best_saved using cross-multiplication.
            let better = best.is_none_or(|(_, best_added, best_saved)| {
                u128::from(added) * u128::from(best_saved)
                    < u128::from(best_added) * u128::from(saved)
            });
            if better {
                best = Some((merge, added, saved));
            }
        };
        for (index, band) in self.bands.iter().enumerate() {
            for (span, pair) in band.spans.windows(2).enumerate() {
                let gap = u64::from(pair[1].0 - pair[0].1);
                consider(Merge::Spans { band: index, span }, gap * band.height(), 1);
            }
            let Some(below) = self.bands.get(index + 1) else {
                continue;
            };
            let height = u64::from(below.bottom - band.top);
            let covered = band.width() * band.height() + below.width() * below.height();
            join_spans(&band.spans, &below.spans, joined);
            consider(
                Merge::Bands { band: index },
                width(joined) * height - covered,
                band.spans.len() + below.spans.len() - joined.len(),
            );
            let (left, right) = hull(&band.spans, &below.spans);
            consider(
                Merge::Bounds { band: index },
                u64::from(right - left) * height - covered,
                band.spans.len() + below.spans.len() - 1,
            );
        }
        best.map(|(merge, _, _)| merge)
    }

    fn apply(&mut self, merge: Merge, joined: &mut Vec<Span>) {
        match merge {
            Merge::Spans { band, span } => {
                let spans = &mut self.bands[band].spans;
                spans[span].1 = spans[span + 1].1;
                spans.remove(span + 1);
            }
            Merge::Bands { band } => {
                let below = self.bands.remove(band + 1);
                let upper = &mut self.bands[band];
                upper.bottom = below.bottom;
                join_spans(&upper.spans, &below.spans, joined);
                // Swap to reuse `upper.spans` as scratch capacity on the next iteration.
                std::mem::swap(&mut upper.spans, joined);
                self.recycle(below);
            }
            Merge::Bounds { band } => {
                let below = self.bands.remove(band + 1);
                let upper = &mut self.bands[band];
                upper.bottom = below.bottom;
                let hull = hull(&upper.spans, &below.spans);
                upper.spans.clear();
                upper.spans.push(hull);
                self.recycle(below);
            }
        }
    }

    fn join_equal_neighbors(&mut self) {
        let mut index = 1;
        while index < self.bands.len() {
            let (upper, lower) = (&self.bands[index - 1], &self.bands[index]);
            if upper.bottom == lower.top && upper.spans == lower.spans {
                let lower = self.bands.remove(index);
                self.bands[index - 1].bottom = lower.bottom;
                self.recycle(lower);
            } else {
                index += 1;
            }
        }
    }
}

fn join_spans(a: &[Span], b: &[Span], out: &mut Vec<Span>) {
    out.clear();
    out.extend_from_slice(a);
    out.extend_from_slice(b);
    out.sort_unstable();
    merge_sorted_spans(out);
}

fn hull(a: &[Span], b: &[Span]) -> Span {
    (a[0].0.min(b[0].0), a[a.len() - 1].1.max(b[b.len() - 1].1))
}

fn width(spans: &[Span]) -> u64 {
    spans
        .iter()
        .map(|&(left, right)| u64::from(right - left))
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_rng::Rng;

    fn rect(x: u32, y: u32, width: u32, height: u32) -> PixelRect {
        PixelRect::new(x, y, width, height)
    }

    fn rects(region: &Region) -> Vec<PixelRect> {
        region.rects().collect()
    }

    #[test]
    fn empty_rectangles_contribute_nothing() {
        assert!(Region::from(rect(3, 3, 0, 5)).is_empty());
        assert!(Region::from_rects([rect(1, 1, 5, 0), rect(2, 2, 0, 0)]).is_empty());
        let region = Region::new();
        assert_eq!(region.bounds(), None);
        assert_eq!(region.area(), 0);
        assert_eq!(region.len(), 0);
    }

    #[test]
    fn touching_rectangles_merge() {
        let side_by_side = Region::from_rects([rect(0, 0, 10, 10), rect(10, 0, 5, 10)]);
        assert_eq!(rects(&side_by_side), [rect(0, 0, 15, 10)]);
        let stacked = Region::from_rects([rect(0, 0, 10, 10), rect(0, 10, 10, 5)]);
        assert_eq!(rects(&stacked), [rect(0, 0, 10, 15)]);
    }

    #[test]
    fn overlapping_rectangles_become_bands() {
        let region = Region::from_rects([rect(0, 0, 10, 10), rect(5, 5, 10, 10)]);
        assert_eq!(
            rects(&region),
            [rect(0, 0, 10, 5), rect(0, 5, 15, 5), rect(5, 10, 10, 5)]
        );
        assert_eq!(region.area(), 175);
        assert_eq!(region.bounds(), Some(rect(0, 0, 15, 15)));
    }

    #[test]
    fn equal_sets_compare_equal() {
        let a = Region::from_rects([rect(0, 0, 20, 10), rect(0, 10, 10, 10)]);
        let b = Region::from_rects([rect(0, 0, 10, 20), rect(10, 0, 10, 10)]);
        assert_eq!(a, b);
        let c = Region::from(rect(0, 0, 10, 20)).union(&Region::from(rect(10, 0, 10, 10)));
        assert_eq!(a, c);
    }

    #[test]
    fn set_operations() {
        let a = Region::from(rect(0, 0, 10, 10));
        let b = Region::from(rect(5, 0, 10, 10));
        assert_eq!(rects(&a.union(&b)), [rect(0, 0, 15, 10)]);
        assert_eq!(rects(&a.intersection(&b)), [rect(5, 0, 5, 10)]);
        assert_eq!(rects(&a.difference(&b)), [rect(0, 0, 5, 10)]);
        assert_eq!(rects(&b.difference(&a)), [rect(10, 0, 5, 10)]);
        assert!(a.difference(&a).is_empty());
        let hole = Region::from(rect(0, 0, 9, 9)).difference(&Region::from(rect(3, 3, 3, 3)));
        assert_eq!(
            rects(&hole),
            [
                rect(0, 0, 9, 3),
                rect(0, 3, 3, 3),
                rect(6, 3, 3, 3),
                rect(0, 6, 9, 3)
            ]
        );
        assert_eq!(
            rects(&hole.clip(rect(2, 2, 2, 2))),
            [rect(2, 2, 2, 1), rect(2, 3, 1, 1)]
        );
    }

    #[test]
    fn add_and_clear() {
        let mut region = Region::new();
        region.add(rect(0, 0, 4, 4));
        region.add(rect(4, 0, 4, 4));
        region.add(rect(100, 100, 0, 4));
        assert_eq!(rects(&region), [rect(0, 0, 8, 4)]);
        region.clear();
        assert!(region.is_empty());
    }

    #[test]
    fn set_reuses_storage() {
        let mut scratch = RegionScratch::default();
        let mut region = Region::from_rects([rect(0, 0, 4, 4), rect(10, 0, 4, 4)]);
        region.set_rect(rect(1, 2, 3, 4));
        assert_eq!(rects(&region), [rect(1, 2, 3, 4)]);
        region.set_rect(rect(1, 2, 0, 4));
        assert!(region.is_empty());
        region.set_rects([rect(0, 0, 10, 10), rect(5, 5, 10, 10)], &mut scratch);
        assert_eq!(
            region,
            Region::from_rects([rect(0, 0, 10, 10), rect(5, 5, 10, 10)])
        );
        let capacity = region.rects.capacity();
        region.set_rects([rect(2, 2, 2, 2)], &mut scratch);
        assert_eq!(rects(&region), [rect(2, 2, 2, 2)]);
        assert_eq!(region.rects.capacity(), capacity, "the storage is kept");
        region.set_rects([], &mut scratch);
        assert!(region.is_empty());
    }

    #[test]
    fn contains_points() {
        let region = Region::from_rects([rect(0, 0, 4, 4), rect(10, 10, 2, 2)]);
        assert!(region.contains(PixelPoint::new(3, 3)));
        assert!(region.contains(PixelPoint::new(11, 11)));
        assert!(!region.contains(PixelPoint::new(4, 3)));
        assert!(!region.contains(PixelPoint::new(9, 10)));
    }

    #[test]
    fn edges_saturate_at_the_end_of_the_range() {
        let far = rect(u32::MAX - 4, u32::MAX - 4, 100, 100);
        let region = Region::from(far);
        assert_eq!(rects(&region), [rect(u32::MAX - 4, u32::MAX - 4, 4, 4)]);
        let union = region.union(&Region::from(rect(0, 0, 1, 1)));
        assert_eq!(union.area(), 17);
        assert_eq!(union.bounds(), Some(rect(0, 0, u32::MAX, u32::MAX)));
    }

    #[test]
    fn simplify_to_the_bounds() {
        let region = Region::from_rects([rect(0, 0, 2, 2), rect(10, 10, 2, 2)]);
        assert_eq!(rects(&region.simplify(1)), [rect(0, 0, 12, 12)]);
        assert_eq!(rects(&region.simplify(0)), [rect(0, 0, 12, 12)]);
        assert_eq!(region.simplify(2), region);
        assert!(Region::new().simplify(1).is_empty());
    }

    #[test]
    fn simplify_prefers_cheap_merges() {
        // Two blocks close together and one far away: the close ones merge first.
        let region = Region::from_rects([
            rect(0, 0, 10, 10),
            rect(12, 0, 10, 10),
            rect(500, 0, 10, 10),
        ]);
        assert_eq!(
            rects(&region.simplify(2)),
            [rect(0, 0, 22, 10), rect(500, 0, 10, 10)]
        );
    }

    /// A set of pixels in a small square, the oracle for the property tests.
    #[derive(Clone, PartialEq, Eq, Debug)]
    struct Bitmap(Vec<bool>);

    const SIDE: u32 = 40;

    impl Bitmap {
        fn of(region: &Region) -> Self {
            let mut bits = vec![false; (SIDE * SIDE) as usize];
            for r in region.rects() {
                assert!(
                    r.right() <= SIDE && r.bottom() <= SIDE,
                    "{r:?} escapes the oracle"
                );
                for y in r.y..r.bottom() {
                    for x in r.x..r.right() {
                        bits[(y * SIDE + x) as usize] = true;
                    }
                }
            }
            Self(bits)
        }

        fn zip(&self, other: &Self, op: impl Fn(bool, bool) -> bool) -> Self {
            Self(
                self.0
                    .iter()
                    .zip(&other.0)
                    .map(|(&a, &b)| op(a, b))
                    .collect(),
            )
        }

        fn count(&self) -> u64 {
            self.0.iter().filter(|&&bit| bit).count() as u64
        }

        fn covers(&self, other: &Self) -> bool {
            self.0.iter().zip(&other.0).all(|(&a, &b)| a || !b)
        }
    }

    fn random_region(rng: &mut Rng) -> Region {
        let count = rng.below(7);
        Region::from_rects((0..count).map(|_| {
            let x = rng.below(SIDE);
            let y = rng.below(SIDE);
            let width = rng.below(SIDE - x + 1).min(16);
            let height = rng.below(SIDE - y + 1).min(16);
            rect(x, y, width, height)
        }))
    }

    fn assert_canonical(region: &Region) {
        assert!(is_canonical(&region.rects), "{region:?}");
    }

    #[test]
    fn operations_match_the_bitmap_oracle() {
        let mut rng = Rng::new(0x5eed_0001);
        let mut scratch = RegionScratch::default();
        for _ in 0..3000 {
            let a = random_region(&mut rng);
            let b = random_region(&mut rng);
            let (bits_a, bits_b) = (Bitmap::of(&a), Bitmap::of(&b));
            assert_canonical(&a);
            assert_eq!(a.area(), bits_a.count());

            let union = a.union(&b);
            assert_canonical(&union);
            assert_eq!(Bitmap::of(&union), bits_a.zip(&bits_b, |x, y| x || y));

            let intersection = a.intersection(&b);
            assert_canonical(&intersection);
            assert_eq!(
                Bitmap::of(&intersection),
                bits_a.zip(&bits_b, |x, y| x && y)
            );

            let difference = a.difference(&b);
            assert_canonical(&difference);
            assert_eq!(Bitmap::of(&difference), bits_a.zip(&bits_b, |x, y| x && !y));

            // Canonical form: the same set built another way compares equal.
            assert_eq!(union, Region::from_rects(a.rects().chain(b.rects())));
            let mut reused = difference.clone();
            reused.set_rects(a.rects().chain(b.rects()), &mut scratch);
            assert_eq!(reused, union);
            assert_eq!(union, b.union(&a));
            assert_eq!(intersection, b.intersection(&a));
        }
    }

    #[test]
    fn simplify_covers_with_at_most_the_requested_rectangles() {
        let mut rng = Rng::new(0x5eed_0002);
        for _ in 0..2000 {
            let region = random_region(&mut rng).union(&random_region(&mut rng));
            let max = 1 + rng.below(4) as usize;
            let simple = region.simplify(max);
            assert_canonical(&simple);
            assert!(simple.len() <= max, "{region:?} -> {simple:?}");
            assert!(Bitmap::of(&simple).covers(&Bitmap::of(&region)));
            assert_eq!(simple.bounds(), region.bounds());
        }
    }

    #[test]
    fn simplifying_into_reused_storage_gives_the_same_regions() {
        let mut rng = Rng::new(0x5eed_0003);
        let mut scratch = RegionScratch::default();
        let mut simple = Region::new();
        for _ in 0..2000 {
            let region = random_region(&mut rng).union(&random_region(&mut rng));
            let max = 1 + rng.below(6) as usize;
            region.simplify_into(max, &mut simple, &mut scratch);
            assert_eq!(simple, region.simplify(max), "{region:?}, {max}");
        }
    }

    #[test]
    fn bounds_and_contains_match_the_oracle() {
        let mut rng = Rng::new(0x5eed_0003);
        for _ in 0..500 {
            let region = random_region(&mut rng);
            let bits = Bitmap::of(&region);
            for y in 0..SIDE {
                for x in 0..SIDE {
                    assert_eq!(
                        region.contains(PixelPoint::new(x, y)),
                        bits.0[(y * SIDE + x) as usize]
                    );
                }
            }
            if let Some(bounds) = region.bounds() {
                let inside = Bitmap::of(&Region::from(bounds));
                assert!(inside.covers(&bits));
            } else {
                assert_eq!(bits.count(), 0);
            }
        }
    }

    #[test]
    fn joined_spans_merge_where_they_meet() {
        let join = |a: &[Span], b: &[Span]| {
            let mut out = vec![(99, 100)];
            join_spans(a, b, &mut out);
            out
        };
        assert_eq!(join(&[(0, 5)], &[(5, 10)]), [(0, 10)]);
        assert_eq!(join(&[(0, 5), (20, 30)], &[(3, 8)]), [(0, 8), (20, 30)]);
        assert_eq!(join(&[], &[(1, 2)]), [(1, 2)]);
        assert_eq!(join(&[], &[]), []);
        assert_eq!(hull(&[(3, 4), (8, 9)], &[(1, 2)]), (1, 9));
        assert_eq!(width(&[(0, 5), (20, 30)]), 15);
    }
}
