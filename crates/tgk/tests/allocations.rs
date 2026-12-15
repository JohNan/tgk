//! Zero-allocation steady-state verification for the frame presentation pipeline.
//!
//! Installs a counting global allocator and verifies that presenting 300 frames (after warm-up)
//! across every transport and workload performs zero heap allocations on any runtime thread.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tgk::term::harness::{Harness, Profile};
use tgk::{
    App, DisplayMode, DynamicResolution, FrameHandle, Options, PixelRect, PixelSize, Renderer,
    Step, SurfaceId, SurfaceOptions, SyntheticRenderer, Transport, Workload,
};

use self::test_scene::Scene;

#[allow(dead_code, reason = "unit-test helper; this test uses only part of it")]
#[path = "../src/test_rng.rs"]
mod test_rng;
#[allow(dead_code, reason = "unit-test helper; this test uses only part of it")]
#[path = "../src/test_scene.rs"]
mod test_scene;

/// Pass-through wrapper around [`System`] that counts allocations while [`COUNTING`] is enabled.
struct Counting;

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

fn count() {
    if COUNTING.load(Ordering::Relaxed) {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
    }
}

// SAFETY: Delegates directly to `System` without altering layouts or pointers; the counter uses
// only lock-free atomics and never allocates.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: Caller upholds `GlobalAlloc::alloc` preconditions for `System`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: Caller upholds `GlobalAlloc::alloc_zeroed` preconditions for `System`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count();
        // SAFETY: `ptr` was allocated by `System` with `layout`, and caller upholds `realloc`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` was allocated by `System` with `layout`, and caller upholds `dealloc`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const TIMEOUT: Duration = Duration::from_secs(120);

/// How long the terminal runs normally between simulated stalls.
const STALL_EVERY: Duration = Duration::from_millis(700);

/// How long each simulated stall lasts.
const STALL_FOR: Duration = Duration::from_millis(250);

/// Number of steady-state frames measured after warm-up.
const FRAMES: u64 = 300;

/// Drives `app` until `surface` has presented at least `frames` frames.
fn present(app: &mut App, surface: SurfaceId, frames: u64) {
    let deadline = Instant::now() + TIMEOUT;
    while app.metrics(surface).expect("metrics").sent() < frames {
        assert!(Instant::now() < deadline, "timed out waiting for frames");
        let step = app
            .next(Some(Instant::now() + Duration::from_millis(50)))
            .expect("app event loop");
        assert!(!matches!(step, Step::Exit(_)), "{step:?}");
    }
}

/// Returns [`Options`] for `transport` with an effectively uncapped frame rate.
fn uncapped(transport: Transport) -> Options {
    Options::default()
        .max_fps(1000.0)
        .transport(Some(transport))
}

/// Opens an app with a single fullscreen surface.
///
/// Uses `renderer` to draw it when given; otherwise the test presents frames directly.
fn open(options: Options, renderer: Option<Box<dyn Renderer>>) -> (App, SurfaceId) {
    let mut app = App::open(options).expect("app opens");
    let mode = DisplayMode::Fullscreen { chrome_rows: 0 };
    let surface = app
        .add_surface(mode, SurfaceOptions::default(), renderer)
        .expect("surface added");
    (app, surface)
}

/// Presents `workload` over `transport` and prints the allocation count over [`FRAMES`] frames.
fn count_frames(workload: Workload, transport: Transport) {
    // Run uncapped to exercise steady-state pacing/fencing quickly. For `Partial`, keep full
    // resolution with small tiles so tiled updates and inline patches are exercised.
    let mut options = uncapped(transport);
    if workload == Workload::Partial {
        options = options
            .tile_size(64)
            .tiling_threshold(1.0)
            .dynamic_resolution(DynamicResolution::Off);
    }
    let (renderer, control) = SyntheticRenderer::new(workload);
    control.set_rate(Some(1000.0));
    let (mut app, surface) = open(options, Some(Box::new(renderer)));
    present(&mut app, surface, 60);
    let start = app.metrics(surface).expect("metrics").sent();
    COUNTING.store(true, Ordering::SeqCst);
    present(&mut app, surface, start + FRAMES);
    report(app);
}

/// Stops counting allocations, closes `app`, and prints the count.
fn report(app: App) {
    COUNTING.store(false, Ordering::SeqCst);
    let allocations = ALLOCATIONS.load(Ordering::SeqCst);
    app.close().expect("closed");
    print!("<allocations {allocations}>");
    std::io::stdout().flush().expect("flushed");
}

/// Presents a series of frames that differ in many ways, then prints how many allocations that
/// took after startup and the first frame.
fn count_varied_frames() {
    let (mut app, surface) = open(uncapped(Transport::Inline), None);
    let size = app.surface_size(surface).expect("a surface");
    let mut frames = varied_frames(size).into_iter();
    let show = |app: &mut App, frame: FrameHandle| {
        app.present(surface, frame).expect("presented");
        let sent = app.metrics(surface).expect("metrics").sent();
        present(app, surface, sent + 1);
    };
    show(&mut app, frames.next().expect("a frame"));
    // The standard library allocates a small amount of memory the first time a thread waits for a
    // message, so let that happen before counting starts.
    let rested = Instant::now() + Duration::from_millis(300);
    while Instant::now() < rested {
        app.next(Some(rested)).expect("app event loop");
    }
    COUNTING.store(true, Ordering::SeqCst);
    for frame in frames {
        show(&mut app, frame);
    }
    report(app);
}

/// Returns 100 frames of a single scene with varied updates.
///
/// Each frame paints over parts of the scene; some also repaint or scroll the whole image.
fn varied_frames(size: PixelSize) -> Vec<FrameHandle> {
    let mut scene = Scene::new(size, 1);
    let whole = PixelRect::from_size(size);
    let frames = (0..100).map(|number| {
        match number % 3 {
            0 => scene.paint(whole),
            1 => scene.scroll(whole),
            _ => {}
        }
        for _ in 0..=scene.rng.below(4) {
            let rect = scene.rect(90);
            scene.paint(rect);
        }
        FrameHandle::owned(scene.frame())
    });
    frames.collect()
}

fn allocations_of(workload: Workload, transport: Transport) -> String {
    allocations_in(Profile::ghostty(), move || {
        count_frames(workload, transport);
    })
}

fn allocations_in(profile: Profile, count: impl FnOnce()) -> String {
    let session = Harness::new(profile)
        // Compact 320×204 surface keeps the test fast.
        .size(20, 6)
        .run(count)
        .expect("session starts");
    // Imitate a busy machine that pauses the terminal from time to time, letting more frames be
    // in flight at once than during warm-up; that must not allocate either.
    let deadline = Instant::now() + TIMEOUT;
    while !session.wait_for(b"<allocations ", STALL_EVERY) && Instant::now() < deadline {
        session.stall(STALL_FOR);
    }
    let outcome = session.wait(TIMEOUT).expect("child exits");
    let output = String::from_utf8_lossy(&outcome.output).into_owned();
    assert!(outcome.status.success(), "{output}");
    let start = output.rfind("<allocations ").expect("allocation count");
    output[start..].to_owned()
}

#[test]
fn full_motion_through_shared_memory_allocates_nothing_once_warm() {
    let allocations = allocations_of(Workload::Motion, Transport::SharedMemory);
    assert_eq!(allocations, "<allocations 0>");
}

#[test]
fn moving_boxes_through_shared_memory_allocate_nothing_once_warm() {
    let allocations = allocations_of(Workload::Partial, Transport::SharedMemory);
    assert_eq!(allocations, "<allocations 0>");
}

#[test]
fn full_motion_through_temporary_files_allocates_nothing_once_warm() {
    let allocations = allocations_of(Workload::Motion, Transport::TempFile);
    assert_eq!(allocations, "<allocations 0>");
}

#[test]
fn moving_boxes_through_temporary_files_allocate_nothing_once_warm() {
    let allocations = allocations_of(Workload::Partial, Transport::TempFile);
    assert_eq!(allocations, "<allocations 0>");
}

#[test]
fn moving_boxes_inline_allocate_nothing_once_warm() {
    let allocations = allocations_of(Workload::Partial, Transport::Inline);
    assert_eq!(allocations, "<allocations 0>");
}

#[test]
fn full_motion_inline_allocates_nothing_once_warm() {
    let allocations = allocations_of(Workload::Motion, Transport::Inline);
    assert_eq!(allocations, "<allocations 0>");
}

#[test]
fn scrolling_text_inline_allocates_nothing_once_warm() {
    let allocations = allocations_of(Workload::Text, Transport::Inline);
    assert_eq!(allocations, "<allocations 0>");
}

#[test]
fn varied_frames_inline_allocate_nothing() {
    let allocations = allocations_in(Profile::ghostty(), count_varied_frames);
    assert_eq!(allocations, "<allocations 0>");
}

#[test]
fn varied_frames_inline_without_image_edits_allocate_nothing() {
    let allocations = allocations_in(Profile::iterm2(), count_varied_frames);
    assert_eq!(allocations, "<allocations 0>");
}
