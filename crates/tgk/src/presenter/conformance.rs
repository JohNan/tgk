//! Presenter conformance tests across every transport, layout mode, and opacity combination
//! against the reference terminal model.
//!
//! Verifies pixel-exact output, zero protocol violations, and full resource cleanup (images,
//! shared-memory objects, and temp files) on both synthetic scenes and golden ECharts captures.

use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use tgk_core::{AlphaMode, CellPos, FrameBuffer, GridSize, PixelPoint, PixelRect, RegionScratch};

use super::tests::{CELL, Link, Rig, SURFACE, pattern, run_motion, scaling, updates};
use super::*;
use crate::test_rng::Rng;

/// A test of each name, which runs `check` through `Transport::$transport` with the arguments
/// that follow it.
macro_rules! tests {
    ($check:ident: $($name:ident: $transport:ident $(, $argument:expr)*;)*) => {
        $(
            #[test]
            fn $name() {
                $check(Transport::$transport $(, $argument)*);
            }
        )*
    };
}

/// How the surface may lay out its picture, as the tiling threshold decides.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Layouts {
    /// One image, always.
    Whole,
    /// Tiles, always, where the transport allows them.
    Tiles,
    /// Tiles for small damage, one image for large: the default.
    Automatic,
}

impl Layouts {
    fn tiling_threshold(self) -> f64 {
        match self {
            Self::Whole => 0.0,
            Self::Tiles => 1.0,
            Self::Automatic => Config::default().tiling_threshold,
        }
    }
}

/// A surface of `geometry` in 32-pixel tiles, laid out as `layouts` says.
fn rig(transport: Transport, layouts: Layouts, geometry: Geometry) -> Rig {
    Rig::with(
        transport,
        geometry,
        Config {
            tile_size: 32,
            tiling_threshold: layouts.tiling_threshold(),
            ..Config::default()
        },
    )
}

/// The premultiplied BGRA pixel of `[blue, green, red]`, straight, and `alpha`.
fn premultiplied([blue, green, red]: [u8; 3], alpha: u8) -> [u8; 4] {
    let scale = |channel: u8| u8::try_from(u16::from(channel) * u16::from(alpha) / 255).unwrap();
    [scale(blue), scale(green), scale(red), alpha]
}

/// Ends the surface: its images are deleted, and nothing is left behind.
fn end(rig: &mut Rig) {
    rig.batch.clear();
    rig.presenter.delete_images(&mut rig.batch);
    rig.deliver(None);
    rig.presenter.finish();
    assert!(rig.model.images().is_empty(), "{:?}", rig.model.images());
    assert!(
        rig.model.violations().is_empty(),
        "{:?}",
        rig.model.violations()
    );
    assert!(!rig.model.is_synchronized() && !rig.model.is_loading());
    let objects = rig.store.objects.lock().unwrap();
    assert!(objects.shared_memory.is_empty() && objects.files.is_empty());
    assert_eq!(rig.model.media().0.shared_memory_count(), 0);
    assert_eq!(rig.model.media().0.file_count(), 0);
}

/// A picture: a [`pattern`], opaque or translucent, with small patches of others over it.
#[derive(Debug, Clone)]
struct Picture {
    seed: u32,
    translucent: bool,
    patches: Vec<(PixelRect, u32)>,
}

impl Picture {
    fn new(seed: u32, translucent: bool) -> Self {
        Self {
            seed,
            translucent,
            patches: Vec::new(),
        }
    }

    fn with_patches(&self, patches: &[(PixelRect, u32)]) -> Self {
        let mut picture = self.clone();
        picture.patches.extend_from_slice(patches);
        picture
    }

    /// The premultiplied BGRA pixel at `x`, `y`. Translucent pictures run through every kind
    /// of alpha: opaque, half, nearly clear and clear.
    fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let point = PixelPoint::new(x, y);
        let seed = self
            .patches
            .iter()
            .rev()
            .find(|(rect, _)| rect.contains(point))
            .map_or(self.seed, |&(_, seed)| seed);
        let [blue, green, red, _] = pattern(seed)(x, y);
        let alpha = if self.translucent {
            match (x + y) % 4 {
                0 => 255,
                1 => 128,
                2 => 1,
                _ => 0,
            }
        } else {
            255
        };
        premultiplied([blue, green, red], alpha)
    }
}

/// One frame of a script: the picture, the damage the renderer reports with it (`None` for
/// all of it), and the layout the automatic choice must make where tiles are allowed, or
/// `None` when nothing must be sent.
struct Step {
    picture: Picture,
    damage: Option<Vec<PixelRect>>,
    automatic: Option<Strategy>,
}

impl Step {
    fn frame(&self, rig: &Rig) -> FrameBuffer {
        let mut frame = rig.frame(|x, y| self.picture.pixel(x, y));
        if let Some(damage) = &self.damage {
            frame
                .damage_mut()
                .set_rects(damage.iter().copied(), &mut RegionScratch::default());
        }
        frame
    }
}

/// A small change inside one of the 160×96 surface's 15 tiles of 32 pixels.
const SMALL: PixelRect = PixelRect::new(40, 20, 6, 6);

/// Small changes spread over 7 of the 15 tiles: too many for tiles to pay off, and more than
/// an inline surface patches one by one.
const SCATTERED: [PixelRect; 6] = [
    PixelRect::new(2, 2, 4, 4),
    PixelRect::new(70, 10, 5, 3),
    PixelRect::new(150, 4, 6, 6),
    PixelRect::new(10, 80, 8, 8),
    PixelRect::new(90, 60, 3, 9),
    PixelRect::new(130, 88, 7, 5),
];

/// Whole pictures, small damage that moves to tiles, scattered damage that moves back, a frame
/// that changes nothing although its damage says otherwise, and a change of opacity.
fn script(translucent: bool) -> Vec<Step> {
    let base = Picture::new(2, translucent);
    let small = |seed| base.with_patches(&[(SMALL, seed)]);
    let scattered = small(8).with_patches(&SCATTERED.map(|rect| (rect, 5)));
    let step = |picture, damage, automatic| Step {
        picture,
        damage,
        automatic,
    };
    vec![
        step(Picture::new(1, translucent), None, Some(Strategy::Single)),
        step(base.clone(), None, Some(Strategy::Single)),
        // Small damage moves to tiles from its second frame on: every tile, then the one that
        // changed.
        step(small(3), Some(vec![SMALL]), Some(Strategy::Single)),
        step(small(4), Some(vec![SMALL]), Some(Strategy::Tiled)),
        step(small(8), Some(vec![SMALL]), Some(Strategy::Tiled)),
        step(
            scattered.clone(),
            Some(SCATTERED.to_vec()),
            Some(Strategy::Single),
        ),
        step(scattered, None, None),
        step(Picture::new(6, translucent), None, Some(Strategy::Single)),
        step(Picture::new(7, !translucent), None, Some(Strategy::Single)),
    ]
}

/// Runs the script, checking the picture after every frame, then ends the surface.
fn conform(transport: Transport, layouts: Layouts, translucent: bool) {
    let mut rig = rig(transport, layouts, SURFACE);
    // Inline data is never tiled.
    let tiles_allowed = transport != Transport::Inline;
    for (index, step) in script(translucent).iter().enumerate() {
        let context = format!("{transport:?}, {layouts:?}, step {index}");
        let sent = rig.show_exactly(step.frame(&rig));
        assert_eq!(sent.is_some(), step.automatic.is_some(), "{context}");
        if let (Some(sent), Some(automatic)) = (sent, step.automatic) {
            let expected = match layouts {
                _ if !tiles_allowed => Strategy::Single,
                Layouts::Whole => Strategy::Single,
                Layouts::Tiles => Strategy::Tiled,
                Layouts::Automatic => automatic,
            };
            assert_eq!(sent.strategy, expected, "{context}");
        }
    }
    end(&mut rig);
}

tests! {
    conform:
    shared_memory_whole_opaque: SharedMemory, Layouts::Whole, false;
    shared_memory_whole_translucent: SharedMemory, Layouts::Whole, true;
    shared_memory_tiles_opaque: SharedMemory, Layouts::Tiles, false;
    shared_memory_tiles_translucent: SharedMemory, Layouts::Tiles, true;
    shared_memory_automatic_opaque: SharedMemory, Layouts::Automatic, false;
    shared_memory_automatic_translucent: SharedMemory, Layouts::Automatic, true;
    temporary_files_whole_opaque: TempFile, Layouts::Whole, false;
    temporary_files_whole_translucent: TempFile, Layouts::Whole, true;
    temporary_files_tiles_opaque: TempFile, Layouts::Tiles, false;
    temporary_files_tiles_translucent: TempFile, Layouts::Tiles, true;
    temporary_files_automatic_opaque: TempFile, Layouts::Automatic, false;
    temporary_files_automatic_translucent: TempFile, Layouts::Automatic, true;
    inline_whole_opaque: Inline, Layouts::Whole, false;
    inline_whole_translucent: Inline, Layouts::Whole, true;
    inline_tiles_opaque: Inline, Layouts::Tiles, false;
    inline_tiles_translucent: Inline, Layouts::Tiles, true;
    inline_automatic_opaque: Inline, Layouts::Automatic, false;
    inline_automatic_translucent: Inline, Layouts::Automatic, true;
}

/// Sends full motion over `transport` at `throughput` bytes per second, expecting scaled frames
/// during motion and an exact full-resolution image once it stops.
fn scaled_then_refined(transport: Transport, throughput: f64) {
    let mut rig = scaling(transport);
    let mut link = Link::new(throughput, Duration::from_micros(300), rig.now);
    let run = run_motion(
        &mut rig,
        &mut link,
        Duration::from_millis(600),
        Duration::from_millis(1800),
    );
    assert!(
        run.sent.iter().any(|&(_, scale)| scale < 1.0),
        "{:?}",
        run.sent
    );
    assert!((run.sent.last().unwrap().1 - 1.0).abs() < f64::EPSILON);
    rig.assert_shows(&rig.frame(pattern(run.last_seed)));
    end(&mut rig);
}

tests! {
    scaled_then_refined:
    shared_memory_scaled_then_refined: SharedMemory, 2e6;
    temporary_files_scaled_then_refined: TempFile, 2e6;
    inline_scaled_then_refined: Inline, 250e3;
}

/// Surface for scrolling and movement tests: 36×14 cells at column 3, row 2 (288×224 pixels).
const MOVING_SURFACE: Geometry = Geometry {
    origin: CellPos::new(3, 2),
    cells: GridSize::new(36, 14),
    cell: CELL,
};

/// Mutable premultiplied BGRA scene updated step by step during conformance tests.
struct Scene {
    size: PixelSize,
    pixels: Vec<[u8; 4]>,
    /// When true, every painted region is opaque.
    opaque: bool,
    rng: Rng,
}

impl Scene {
    fn new(size: PixelSize, seed: u64) -> Self {
        let mut scene = Self {
            size,
            pixels: vec![[0; 4]; size.width as usize * size.height as usize],
            opaque: seed % 4 < 2,
            rng: Rng::new(seed),
        };
        scene.paint(PixelRect::from_size(size));
        scene
    }

    /// Returns a random rectangle inside the scene, up to `most` pixels on each side.
    fn rect(&mut self, most: u32) -> PixelRect {
        let width = 1 + self.rng.below(most.min(self.size.width));
        let height = 1 + self.rng.below(most.min(self.size.height));
        let x = self.rng.below(self.size.width - width + 1);
        let y = self.rng.below(self.size.height - height + 1);
        PixelRect::new(x, y, width, height)
    }

    /// Fills `rect` with synthetic text-like strokes, a gradient, or noise (opaque or translucent).
    fn paint(&mut self, rect: PixelRect) {
        let kind = self.rng.below(4);
        let seed = self.rng.byte();
        let clear = self.rng.below(4) == 0 && !self.opaque;
        let alpha = if clear { 128 } else { 255 };
        for y in rect.y..rect.bottom() {
            for x in rect.x..rect.right() {
                let byte = |value: u32| value.to_le_bytes()[0];
                let color = match kind {
                    // Flat background with scattered strokes.
                    0 | 1 if self.rng.below(6) > 0 => [seed, 240, 250],
                    0 | 1 => [seed, byte(x % 3 * 90), byte(y % 5 * 40)],
                    2 => [byte(x / 2), byte(y / 2), seed],
                    _ => [self.rng.byte(), self.rng.byte(), self.rng.byte()],
                };
                self.pixels[(y * self.size.width + x) as usize] = premultiplied(color, alpha);
            }
        }
    }

    /// Scrolls `rect` horizontally or vertically by up to 30 pixels and fills the revealed area.
    fn scroll(&mut self, rect: PixelRect) {
        let by = self.rng.below(61).cast_signed() - 30;
        if self.rng.below(4) == 0 {
            self.shift(rect, (by, 0));
        } else {
            self.shift(rect, (0, by));
        }
    }

    /// Shifts `rect` by `(dx, dy)` (copying each pixel from `(x + dx, y + dy)`) and fills exposed
    /// pixels with random colors.
    fn shift(&mut self, rect: PixelRect, (dx, dy): (i32, i32)) {
        let before = self.pixels.clone();
        let at = |x: u32, y: u32| (y * self.size.width + x) as usize;
        for y in rect.y..rect.bottom() {
            for x in rect.x..rect.right() {
                let source = x.checked_add_signed(dx).zip(y.checked_add_signed(dy));
                let source = source.filter(|&(x, y)| rect.contains(PixelPoint::new(x, y)));
                self.pixels[at(x, y)] = match source {
                    Some((x, y)) => before[at(x, y)],
                    None => [self.rng.byte(), self.rng.byte(), self.rng.byte(), 255],
                };
            }
        }
    }

    fn frame(&self) -> FrameBuffer {
        let pixels = self.pixels.as_flattened().to_vec();
        let mut frame = FrameBuffer::from_pixels(
            pixels,
            self.size,
            PixelFormat::Bgra8,
            AlphaMode::Premultiplied,
        )
        .unwrap();
        frame.damage_mut().set_rect(PixelRect::from_size(self.size));
        frame
    }
}

/// Counts how often updates used advanced delivery paths.
#[derive(Debug, Default)]
struct Forms {
    /// Updates that copied moved pixels within the terminal.
    reused: usize,
    /// Updates that sent lower-resolution patches.
    coarse: usize,
    /// Updates that placed overlay patches on top of the image.
    laid: usize,
}

/// Runs random scrolls, edits, and pauses for a terminal supporting `updates` at varying link
/// speeds, verifying the final image is exact once the surface settles.
fn changes_conform(updates: ImageUpdates, seed: u64, forms: &mut Forms) {
    let mut rig = Rig::with(
        Transport::Inline,
        MOVING_SURFACE,
        Config {
            tile_size: 96,
            updates,
            scale: ScaleConfig {
                enabled: seed.is_multiple_of(2),
                ..ScaleConfig::default()
            },
            ..Config::default()
        },
    );
    // Allow overlay patches, as an application does when no other surface overlaps this one.
    rig.presenter.allow_overlays(true);
    let size = MOVING_SURFACE.size();
    let mut scene = Scene::new(size, seed);
    rig.show(scene.frame());
    // Simulated link throughput estimate (100 KB/s to 10 MB/s).
    let mut throughput = 1e5;
    for step in 0..40 {
        match scene.rng.below(16) {
            0 => scene.paint(PixelRect::from_size(size)),
            1..=5 => {
                for _ in 0..scene.rng.below(6) {
                    let rect = scene.rect(90);
                    scene.paint(rect);
                }
            }
            6..=12 => {
                let rect = if scene.rng.below(2) == 0 {
                    PixelRect::from_size(size)
                } else {
                    PixelRect::new(30, 20, 230, 190)
                };
                scene.scroll(rect);
                if scene.rng.below(3) == 0 {
                    let rect = scene.rect(60);
                    scene.paint(rect);
                }
            }
            13 => throughput = [1e5, 1e6, 1e7][scene.rng.below(3) as usize],
            14 => rig.presenter.forget_images(),
            _ => {
                rig.settle();
                rig.assert_shows(&scene.frame());
            }
        }
        if scene.rng.below(8) == 0 {
            // Advance the clock to trigger a periodic check that the terminal still has the image.
            rig.now += Duration::from_secs(1);
        }
        if let Some(sent) = rig.show(scene.frame()) {
            // An update that reuses moved pixels copies them into place and then copies the result
            // to the displayed frame, so it uses more than one copy command.
            let commands = rig.commands();
            let copies = commands.iter().filter(|(action, _)| *action == 'c');
            let whole = commands.iter().any(|(action, _)| *action == 'T');
            forms.reused += usize::from(copies.count() > 1);
            forms.coarse += usize::from(sent.scale < 1.0 && !whole);
            let laid = commands.iter().any(|(action, _)| *action == 'p');
            forms.laid += usize::from(laid);
        }
        rig.presenter.estimates = Estimates::measured(throughput);
        assert!(rig.errors.is_empty(), "step {step}: {:?}", rig.errors);
    }
    rig.settle();
    rig.assert_shows(&scene.frame());
    end(&mut rig);
}

#[test]
fn content_moves_unharmed_while_the_image_is_checked_for() {
    let mut rig = Rig::with(Transport::Inline, MOVING_SURFACE, Config::default());
    let size = MOVING_SURFACE.size();
    let mut scene = Scene::new(size, 1);
    rig.show_exactly(scene.frame());
    // Shift by whole blocks so only the newly exposed area is refined later, not the moved content.
    for distance in [(-64, 0), (0, -64), (-64, -64)] {
        // This update moves the top-left corner elsewhere and overwrites (0, 0) to check that the
        // terminal still has the image. The moved content must not pick up that overwritten pixel.
        rig.now += Duration::from_secs(2);
        scene.shift(PixelRect::from_size(size), distance);
        rig.show(scene.frame());
        let commands = String::from_utf8_lossy(&rig.batch).into_owned();
        assert!(commands.contains("a=c") && commands.contains("s=1,v=1"));
        rig.settle();
        rig.assert_shows(&scene.frame());
    }
}

#[test]
fn changes_over_a_link_conform() {
    let mut forms = Forms::default();
    for seed in 0..8 {
        changes_conform(ImageUpdates::ALL, seed, &mut forms);
    }
    assert!(forms.reused > 50 && forms.coarse > 10, "{forms:?}");
}

#[test]
fn changes_over_a_link_conform_without_every_update() {
    let terminals = [
        updates([false, false, false, false]),
        updates([true, false, false, false]),
        updates([false, true, false, false]),
        updates([true, true, false, true]),
        updates([true, true, true, false]),
    ];
    let mut forms = Forms::default();
    for (index, updates) in (1..).zip(terminals) {
        for seed in [0, 1, 3] {
            changes_conform(updates, 100 * index + seed, &mut forms);
        }
    }
    assert!(forms.laid > 10, "{forms:?}");
}

/// The surface the charts are shown on: 43×16 cells at column 1, row 1, 344×256 pixels, as
/// large as the reviewed pictures, which are 350×262.
const CHART_SURFACE: Geometry = Geometry {
    origin: CellPos::new(1, 1),
    cells: GridSize::new(43, 16),
    cell: CELL,
};

/// The reviewed pictures of the ECharts examples, in the order of their names, cut to the
/// charts' surface, as premultiplied BGRA: read once, for every test that shows them.
static CHARTS: LazyLock<Vec<Vec<u8>>> = LazyLock::new(|| {
    let directory = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/golden/echarts");
    let mut paths: Vec<_> = std::fs::read_dir(directory)
        .expect("the reviewed pictures")
        .map(|entry| entry.expect("the reviewed pictures").path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "png"))
        .collect();
    paths.sort();
    assert!(paths.len() > 40, "{} pictures in {directory}", paths.len());
    paths
        .iter()
        .map(|path| chart(path, CHART_SURFACE.size()))
        .collect()
});

/// The picture at `path`, cut to `size`, as premultiplied BGRA.
fn chart(path: &Path, size: PixelSize) -> Vec<u8> {
    let picture = crate::png::decode(&std::fs::read(path).unwrap())
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    assert!(picture.size().width >= size.width && picture.size().height >= size.height);
    let view = picture.view();
    let mut pixels = Vec::with_capacity(size.width as usize * size.height as usize * 4);
    for y in 0..size.height {
        for &[red, green, blue, alpha] in view.span(y, 0, size.width).as_chunks::<4>().0 {
            pixels.extend_from_slice(&premultiplied([blue, green, red], alpha));
        }
    }
    pixels
}

/// A frame of `pixels`, premultiplied BGRA of `size`, with `damage`, or all of it damaged.
fn chart_frame(pixels: &[u8], size: PixelSize, damage: Option<PixelRect>) -> FrameBuffer {
    let mut frame = FrameBuffer::from_pixels(
        pixels.to_vec(),
        size,
        PixelFormat::Bgra8,
        AlphaMode::Premultiplied,
    )
    .unwrap();
    frame
        .damage_mut()
        .set_rect(damage.unwrap_or(PixelRect::from_size(size)));
    frame
}

/// `base` with `rect` of `over` over it, both premultiplied BGRA of `size`.
fn patched(base: &[u8], over: &[u8], rect: PixelRect, size: PixelSize) -> Vec<u8> {
    let mut pixels = base.to_vec();
    let stride = size.width as usize * 4;
    for y in rect.y..rect.bottom() {
        let span = y as usize * stride + rect.x as usize * 4
            ..y as usize * stride + rect.right() as usize * 4;
        pixels[span.clone()].copy_from_slice(&over[span]);
    }
    pixels
}

/// Charts through `transport`, laid out as `layouts` says. Each chart whole; then a tooltip's
/// worth of the next over it, said to be all that changed; then the chart again, said to have
/// changed all over; then the chart once more, unchanged but said to have changed, which
/// sends nothing. After each, the model shows the frame exactly; at the end, nothing is left.
fn charts_conform(transport: Transport, layouts: Layouts) {
    let mut rig = rig(transport, layouts, CHART_SURFACE);
    let size = CHART_SURFACE.size();
    for (index, chart) in CHARTS.iter().enumerate() {
        let next = &CHARTS[(index + 1) % CHARTS.len()];
        // Where the tooltip goes moves from chart to chart, across tiles.
        let step = u32::try_from(index).unwrap();
        let tooltip = PixelRect::new(8 + step * 37 % 230, 6 + step * 23 % 200, 96, 44);
        let with_tooltip = patched(chart, next, tooltip, size);
        // What is shown, its damage, and whether anything is sent for it.
        let steps = [
            (chart, None, "whole", true),
            (&with_tooltip, Some(tooltip), "tooltip", true),
            (chart, None, "tooltip gone", true),
            (chart, None, "unchanged", false),
        ];
        for (pixels, damage, what, sent) in steps {
            let shown = rig.show_exactly(chart_frame(pixels, size, damage));
            assert_eq!(
                shown.is_some(),
                sent,
                "{transport:?}, {layouts:?}, chart {index}, {what}"
            );
        }
    }
    end(&mut rig);
}

tests! {
    charts_conform:
    shared_memory_whole_charts: SharedMemory, Layouts::Whole;
    shared_memory_tiles_charts: SharedMemory, Layouts::Tiles;
    shared_memory_automatic_charts: SharedMemory, Layouts::Automatic;
    temporary_files_whole_charts: TempFile, Layouts::Whole;
    temporary_files_tiles_charts: TempFile, Layouts::Tiles;
    temporary_files_automatic_charts: TempFile, Layouts::Automatic;
    inline_whole_charts: Inline, Layouts::Whole;
    inline_tiles_charts: Inline, Layouts::Tiles;
    inline_automatic_charts: Inline, Layouts::Automatic;
}
