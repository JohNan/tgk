//! Synthetic animated renderer for benchmarking and demos without a web engine.
//!
//! Includes three workloads modeled on real interactive content:
//! - [`Workload::Motion`]: pans a textured image across the full viewport (100% dirty per frame,
//!   like panning a map).
//! - [`Workload::Partial`]: moves a few solid boxes over a static background (low dirty area,
//!   like an animated chart).
//! - [`Workload::Text`]: scrolls high-contrast synthetic text lines (full-frame scroll with
//!   sharp edges).
//!
//! Frames are rendered on a dedicated background thread at the target FPS into pooled
//! premultiplied BGRA8 buffers.

use std::fmt;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tgk_core::{
    Activity, AlphaMode, EventSink, FrameBuffer, FramePool, InputEvent, PixelFormat, PixelRect,
    PixelSize, RegionScratch, Renderer, RendererError, RendererEvent, Viewport,
};

/// Animation scene rendered by [`SyntheticRenderer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Workload {
    /// Smoothly panning patterned image where every pixel changes each frame.
    Motion,
    /// Four bouncing boxes over a static background with localized damage.
    Partial,
    /// Scrolling rows of crisp synthetic text.
    Text,
}

impl Workload {
    /// All workloads in standard benchmark order.
    pub const ALL: [Self; 3] = [Self::Motion, Self::Partial, Self::Text];

    /// Short lowercase identifier (`"motion"`, `"partial"`, or `"text"`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Motion => "motion",
            Self::Partial => "partial",
            Self::Text => "text",
        }
    }
}

impl fmt::Display for Workload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Pan distance in pixels along each axis before reversing direction.
const PAN: u32 = 256;

/// Pan step in pixels per frame.
const STEP: u32 = 4;

const BOXES: usize = 4;
const BOX_SIDE: u32 = 80;

/// Number of reusable frame buffers kept in the pool.
const POOL: usize = 4;

/// Built-in animated [`Renderer`] for benchmarking and demos.
///
/// Draws premultiplied BGRA8 frames on a background thread at the configured frame rate using a
/// [`FramePool`]. Use the paired [`SyntheticControl`] handle to switch [`Workload`]s, adjust
/// frame rate, or pause/resume animation at runtime.
#[derive(Debug)]
pub struct SyntheticRenderer {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

/// Thread-safe handle for controlling a running [`SyntheticRenderer`].
#[derive(Debug, Clone)]
pub struct SyntheticControl {
    shared: Arc<Shared>,
}

#[derive(Debug)]
struct Shared {
    settings: Mutex<Settings>,
    changed: Condvar,
}

#[derive(Debug, Clone)]
struct Settings {
    workload: Workload,
    paused: bool,
    rate: Option<f64>,
    viewport: Option<Viewport>,
    full_frame: bool,
    stopped: bool,
    frames: u64,
}

impl Shared {
    fn settings(&self) -> MutexGuard<'_, Settings> {
        self.settings.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn update(&self, change: impl FnOnce(&mut Settings)) {
        change(&mut self.settings());
        self.changed.notify_all();
    }
}

impl SyntheticRenderer {
    /// Creates a new synthetic renderer initialized to `workload` and its [`SyntheticControl`].
    #[must_use]
    pub fn new(workload: Workload) -> (Self, SyntheticControl) {
        let shared = Arc::new(Shared {
            settings: Mutex::new(Settings {
                workload,
                paused: false,
                rate: None,
                viewport: None,
                full_frame: true,
                stopped: false,
                frames: 0,
            }),
            changed: Condvar::new(),
        });
        let control = SyntheticControl {
            shared: Arc::clone(&shared),
        };
        (
            Self {
                shared,
                thread: None,
            },
            control,
        )
    }
}

impl SyntheticControl {
    /// Returns the currently active [`Workload`].
    #[must_use]
    pub fn workload(&self) -> Workload {
        self.shared.settings().workload
    }

    /// Switches to `workload` starting on the next frame (triggering a full repaint).
    pub fn set_workload(&self, workload: Workload) {
        self.shared.update(|settings| {
            if settings.workload != workload {
                settings.workload = workload;
                settings.full_frame = true;
            }
        });
    }

    /// Returns `true` if frame production is paused.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.shared.settings().paused
    }

    /// Pauses (`true`) or resumes (`false`) frame production.
    pub fn set_paused(&self, paused: bool) {
        self.shared.update(|settings| settings.paused = paused);
    }

    /// Overrides the target frame rate in FPS, or passes `None` to follow the viewport's
    /// `max_fps` setting. Non-positive or non-finite values are treated as `None`.
    pub fn set_rate(&self, fps: Option<f64>) {
        let fps = fps.filter(|fps| fps.is_finite() && *fps > 0.0);
        self.shared.update(|settings| settings.rate = fps);
    }

    /// Total number of frames generated so far.
    #[must_use]
    pub fn frames(&self) -> u64 {
        self.shared.settings().frames
    }
}

impl Renderer for SyntheticRenderer {
    fn start(&mut self, viewport: Viewport, sink: EventSink) -> Result<(), RendererError> {
        if self.thread.is_some() {
            return Ok(());
        }
        self.shared.update(|settings| {
            settings.viewport = Some(viewport);
            settings.stopped = false;
            settings.full_frame = true;
        });
        let shared = Arc::clone(&self.shared);
        let thread = std::thread::Builder::new()
            .name("tgk-synthetic".into())
            .spawn(move || run(&shared, &sink))
            .map_err(|source| RendererError::Io {
                action: "spawn synthetic renderer thread",
                source,
            })?;
        self.thread = Some(thread);
        Ok(())
    }

    fn set_viewport(&mut self, viewport: Viewport) -> Result<(), RendererError> {
        self.shared.update(|settings| {
            settings.viewport = Some(viewport);
            settings.full_frame = true;
        });
        Ok(())
    }

    fn input(&mut self, _event: InputEvent) -> Result<(), RendererError> {
        Ok(())
    }

    fn set_activity(&mut self, _activity: Activity) -> Result<(), RendererError> {
        Ok(())
    }

    fn request_full_frame(&mut self) -> Result<(), RendererError> {
        self.shared.update(|settings| settings.full_frame = true);
        Ok(())
    }

    fn stop(&mut self) -> Result<(), RendererError> {
        self.shared.update(|settings| settings.stopped = true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        Ok(())
    }
}

impl Drop for SyntheticRenderer {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Background render loop: skips ticks when all pooled buffers are still in flight so memory
/// stays bounded under backpressure.
fn run(shared: &Shared, sink: &EventSink) {
    let pool = FramePool::new(POOL);
    let mut buffers = 0;
    let mut scene = Scene::default();
    let mut next = Instant::now();
    let mut tick: u64 = 0;
    loop {
        let settings = {
            let mut settings = shared.settings();
            while settings.paused && !settings.stopped {
                settings = shared
                    .changed
                    .wait(settings)
                    .unwrap_or_else(PoisonError::into_inner);
                next = Instant::now();
            }
            if settings.stopped {
                break;
            }
            settings.clone()
        };
        let Some(viewport) = settings.viewport else {
            break;
        };
        let buffer = pool.try_take().or_else(|| {
            (buffers < POOL).then(|| {
                buffers += 1;
                let mut buffer = FrameBuffer::default();
                // Pre-size damage storage for worst-case old + new box rectangles to avoid per-frame allocations.
                let rects = 2 * BOXES;
                buffer.damage_mut().reserve((2 * rects - 1) * rects);
                buffer
            })
        });
        if let Some(mut buffer) = buffer {
            if buffer.size() != viewport.size || buffer.format() != PixelFormat::Bgra8 {
                buffer.reset(viewport.size, PixelFormat::Bgra8, AlphaMode::Premultiplied);
            }
            // Consume full_frame only once we actually have a buffer to draw into.
            let full = std::mem::take(&mut shared.settings().full_frame);
            scene.draw(settings.workload, tick, full, &mut buffer);
            if !sink.send(RendererEvent::Frame(pool.lease(buffer))) {
                break;
            }
            tick += 1;
            shared.settings().frames += 1;
        }
        let rate = settings
            .rate
            .unwrap_or(f64::from(viewport.max_fps))
            .max(1.0);
        next += Duration::from_secs_f64(1.0 / rate);
        let now = Instant::now();
        // Do not burst to catch up after a slow frame.
        next = next.max(now);
        let settings = shared.settings();
        if !settings.stopped && !settings.full_frame {
            let _ = shared
                .changed
                .wait_timeout(settings, next.saturating_duration_since(now));
        }
    }
    let _ = sink.send(RendererEvent::Closed);
}

/// Lazily generated backing textures cached per viewport size.
#[derive(Default)]
struct Scene {
    size: PixelSize,
    picture: Vec<u8>,
    picture_size: PixelSize,
    text: Vec<u8>,
    text_size: PixelSize,
    boxes: [PixelRect; BOXES],
    damage: Vec<PixelRect>,
    scratch: RegionScratch,
}

impl Scene {
    fn draw(&mut self, workload: Workload, tick: u64, full: bool, buffer: &mut FrameBuffer) {
        let size = buffer.size();
        if size != self.size {
            self.size = size;
            self.boxes = [PixelRect::default(); BOXES];
        }
        let width = size.width + PAN;
        let offset = pan(tick);
        match workload {
            Workload::Motion => copy_window(self.picture(), width, (offset, offset), buffer),
            Workload::Text => copy_window(self.text(), size.width, (0, offset), buffer),
            Workload::Partial => copy_window(self.picture(), width, (0, 0), buffer),
        }
        self.damage.clear();
        if workload == Workload::Partial {
            for (index, rect) in self.boxes.iter_mut().enumerate() {
                let moved = box_at(index, tick, size);
                self.damage.push(*rect);
                self.damage.push(moved);
                *rect = moved;
                fill_box(buffer, moved, index);
            }
        }
        if full || workload != Workload::Partial {
            buffer.damage_mut().set_rect(PixelRect::from_size(size));
        } else {
            buffer
                .damage_mut()
                .set_rects(self.damage.iter().copied(), &mut self.scratch);
        }
    }

    fn picture(&mut self) -> &[u8] {
        if self.picture_size != self.size {
            self.picture_size = self.size;
            let (width, height) = (self.size.width + PAN, self.size.height + PAN);
            paint(&mut self.picture, width, height, landscape);
        }
        &self.picture
    }

    fn text(&mut self) -> &[u8] {
        if self.text_size != self.size {
            self.text_size = self.size;
            paint(
                &mut self.text,
                self.size.width,
                self.size.height + PAN,
                page,
            );
        }
        &self.text
    }
}

fn paint(pixels: &mut Vec<u8>, width: u32, height: u32, at: fn(u32, u32) -> [u8; 4]) {
    pixels.resize(width as usize * height as usize * 4, 0);
    for y in 0..height {
        let row = &mut pixels[(y * width) as usize * 4..][..width as usize * 4];
        for (pixel, x) in row.as_chunks_mut::<4>().0.iter_mut().zip(0..) {
            *pixel = at(x, y);
        }
    }
}

/// Triangle-wave pan offset oscillating between `0` and [`PAN`].
fn pan(tick: u64) -> u32 {
    let period = u64::from(PAN / STEP) * 2;
    let phase = u32::try_from(tick % period).unwrap_or(0) * STEP;
    if phase <= PAN { phase } else { 2 * PAN - phase }
}

fn copy_window(source: &[u8], stride: u32, offset: (u32, u32), buffer: &mut FrameBuffer) {
    let size = buffer.size();
    let row_len = size.width as usize * 4;
    for y in 0..size.height {
        let start = ((y + offset.1) * stride + offset.0) as usize * 4;
        buffer
            .row_mut(y)
            .copy_from_slice(&source[start..start + row_len]);
    }
}

fn box_at(index: usize, tick: u64, size: PixelSize) -> PixelRect {
    let edge = BOX_SIDE.min(size.width).min(size.height);
    let bounce = |speed: u64, length: u32| {
        let range = u64::from(length.saturating_sub(edge));
        if range == 0 {
            return 0;
        }
        let position = (tick * speed + index as u64 * 97) % (2 * range);
        u32::try_from(if position <= range {
            position
        } else {
            2 * range - position
        })
        .unwrap_or(0)
    };
    PixelRect::new(
        bounce(3 + index as u64, size.width),
        bounce(2 + index as u64 * 2, size.height),
        edge,
        edge,
    )
}

fn fill_box(buffer: &mut FrameBuffer, rect: PixelRect, index: usize) {
    const COLORS: [[u8; 4]; BOXES] = [
        [60, 80, 230, 255],
        [230, 160, 40, 255],
        [90, 200, 90, 255],
        [200, 70, 200, 255],
    ];
    for y in rect.y..rect.bottom() {
        let row = buffer.row_mut(y);
        let span = &mut row[rect.x as usize * 4..rect.right() as usize * 4];
        for pixel in span.as_chunks_mut::<4>().0 {
            *pixel = COLORS[index];
        }
    }
}

/// Procedural BGRA8 pattern (gradient, grid, discs, and subtle grain) detailed enough to
/// exercise compression realistically.
fn landscape(x: u32, y: u32) -> [u8; 4] {
    let byte = |value: u32| u8::try_from(value.min(255)).unwrap_or(u8::MAX);
    let (mut red, mut green, mut blue) =
        (40 + x % 512 / 4, 60 + y % 512 / 5, 140 + (x + y) % 256 / 3);
    if x.is_multiple_of(64) || y.is_multiple_of(64) {
        (red, green, blue) = (230, 230, 230);
    }
    let (cx, cy) = (x % 160, y % 160);
    let (dx, dy) = (cx.abs_diff(80), cy.abs_diff(80));
    if dx * dx + dy * dy < 40 * 40 {
        let hue = (x / 160 * 7 + y / 160 * 13) % 6;
        (red, green, blue) = [
            (220, 70, 60),
            (240, 190, 50),
            (70, 190, 110),
            (60, 140, 230),
            (160, 90, 220),
            (230, 120, 170),
        ][hue as usize];
    }
    let grain = (x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(2_246_822_519)) >> 29;
    [
        byte(blue + grain),
        byte(green + grain),
        byte(red + grain),
        255,
    ]
}

/// Procedural BGRA8 synthetic document page with crisp dark glyph-like strokes on light paper.
fn page(x: u32, y: u32) -> [u8; 4] {
    const LINE: u32 = 24;
    const MARGIN: u32 = 16;
    let paper = [246, 244, 240, 255];
    let (line, within) = (y / LINE, y % LINE);
    if !(6..18).contains(&within) || x < MARGIN {
        return paper;
    }
    // Words of glyphs: each glyph 7 pixels and a gap, each word a hashed number of glyphs.
    let column = x - MARGIN;
    let hash = |value: u32| value.wrapping_mul(2_654_435_761) >> 27;
    let word = column / 64;
    // Up to 47 pixels of the 64.
    let length = 16 + hash(line * 131 + word);
    let glyph = column % 64;
    if glyph >= length || glyph % 8 == 7 {
        return paper;
    }
    // Glyphs differ in their strokes, by line and position.
    let stroke = hash(line * 7 + column / 8) >> 2;
    let inside = match stroke % 4 {
        0 => within != 11,
        1 => glyph % 8 < 2 || within == 17,
        2 => glyph % 8 > 4 || within == 6,
        _ => !(within + glyph).is_multiple_of(3),
    };
    if inside { [40, 36, 30, 255] } else { paper }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use tgk_core::Region;

    use super::*;

    fn frame_of(workload: Workload, tick: u64, full: bool, scene: &mut Scene) -> FrameBuffer {
        let mut buffer = FrameBuffer::new(
            PixelSize::new(320, 200),
            PixelFormat::Bgra8,
            AlphaMode::Premultiplied,
        );
        scene.draw(workload, tick, full, &mut buffer);
        buffer
    }

    #[test]
    fn motion_and_text_change_everything() {
        let mut scene = Scene::default();
        for workload in [Workload::Motion, Workload::Text] {
            let first = frame_of(workload, 0, false, &mut scene);
            let second = frame_of(workload, 1, false, &mut scene);
            assert_ne!(first.pixels(), second.pixels(), "{workload}");
            assert_eq!(
                second.damage(),
                &Region::from(PixelRect::new(0, 0, 320, 200))
            );
        }
    }

    #[test]
    fn partial_motion_damages_only_the_boxes() {
        let mut scene = Scene::default();
        let first = frame_of(Workload::Partial, 0, true, &mut scene);
        assert_eq!(first.damage().area(), 320 * 200);
        let second = frame_of(Workload::Partial, 1, false, &mut scene);
        let damage = second.damage().clone();
        assert!(damage.area() < 320 * 200 / 2, "{}", damage.area());
        // Every changed pixel is damaged.
        let view = (first.view(), second.view());
        for y in 0..200 {
            for x in 0..320 {
                if view.0.span(y, x, 1) != view.1.span(y, x, 1) {
                    assert!(
                        damage.contains(tgk_core::PixelPoint::new(x, y)),
                        "({x}, {y})"
                    );
                }
            }
        }
    }

    #[test]
    fn boxes_stay_inside_any_surface() {
        for size in [
            PixelSize::new(64, 48),
            PixelSize::new(80, 80),
            PixelSize::new(10, 3),
            PixelSize::new(1600, 1000),
        ] {
            let bounds = PixelRect::from_size(size);
            for tick in 0..2000 {
                for index in 0..BOXES {
                    let rect = box_at(index, tick, size);
                    assert_eq!(rect.intersection(bounds), Some(rect), "{size} at {tick}");
                }
            }
        }
    }

    #[test]
    fn the_pan_goes_back_and_forth() {
        let offsets: Vec<u32> = (0..130).map(pan).collect();
        assert_eq!(offsets[0], 0);
        assert_eq!(offsets[64], PAN);
        assert_eq!(offsets[128], 0);
        assert!(offsets.iter().all(|&offset| offset <= PAN));
    }

    #[test]
    fn frames_arrive_at_the_rate_and_pause() {
        let (mut renderer, control) = SyntheticRenderer::new(Workload::Partial);
        let (events, received) = mpsc::sync_channel(64);
        let sink = EventSink::new(move |event| events.send(event).is_ok());
        let viewport = Viewport::new(PixelSize::new(64, 48)).with_max_fps(200.0);
        renderer.start(viewport, sink).unwrap();
        let first = received.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(&first, RendererEvent::Frame(frame) if frame.size() == viewport.size));
        drop(first);
        for _ in 0..5 {
            assert!(matches!(
                received.recv_timeout(Duration::from_secs(5)),
                Ok(RendererEvent::Frame(_))
            ));
        }
        control.set_paused(true);
        assert!(control.is_paused());
        // Drain what was drawn before the pause took hold, then nothing comes.
        while received.recv_timeout(Duration::from_millis(100)).is_ok() {}
        let paused_at = control.frames();
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(control.frames(), paused_at);
        control.set_workload(Workload::Motion);
        control.set_rate(Some(1000.0));
        control.set_paused(false);
        assert!(matches!(
            received.recv_timeout(Duration::from_secs(5)),
            Ok(RendererEvent::Frame(_))
        ));
        assert_eq!(control.workload(), Workload::Motion);
        renderer.stop().unwrap();
        let rest: Vec<RendererEvent> = received.try_iter().collect();
        assert!(
            matches!(rest.last(), Some(RendererEvent::Closed)),
            "{rest:?}"
        );
    }
}
