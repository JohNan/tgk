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
    App, DisplayMode, DynamicResolution, Options, Step, SurfaceOptions, SyntheticRenderer,
    Transport, Workload,
};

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

/// Number of steady-state frames measured after warm-up.
const FRAMES: u64 = 300;

/// Drives `app` until `surface` has presented at least `frames` frames.
fn present(app: &mut App, surface: tgk::SurfaceId, frames: u64) {
    let deadline = Instant::now() + TIMEOUT;
    while app.metrics(surface).expect("metrics").sent() < frames {
        assert!(Instant::now() < deadline, "timed out waiting for frames");
        let step = app
            .next(Some(Instant::now() + Duration::from_millis(50)))
            .expect("app event loop");
        assert!(!matches!(step, Step::Exit(_)), "{step:?}");
    }
}

/// Presents `workload` over `transport` and prints the allocation count over [`FRAMES`] frames.
fn count_frames(workload: Workload, transport: Transport) {
    // Run uncapped to exercise steady-state pacing/fencing quickly. For `Partial`, keep full
    // resolution with small tiles so tiled updates and inline patches are exercised.
    let mut options = Options::default()
        .max_fps(1000.0)
        .transport(Some(transport));
    if workload == Workload::Partial {
        options = options
            .tile_size(64)
            .tiling_threshold(1.0)
            .dynamic_resolution(DynamicResolution::Off);
    }
    let mut app = App::open(options).expect("app opens");
    let (renderer, control) = SyntheticRenderer::new(workload);
    control.set_rate(Some(1000.0));
    let surface = app
        .add_surface(
            DisplayMode::Fullscreen { chrome_rows: 0 },
            SurfaceOptions::default(),
            Some(Box::new(renderer)),
        )
        .expect("surface added");
    present(&mut app, surface, 60);
    let start = app.metrics(surface).expect("metrics").sent();
    COUNTING.store(true, Ordering::SeqCst);
    present(&mut app, surface, start + FRAMES);
    COUNTING.store(false, Ordering::SeqCst);
    let allocations = ALLOCATIONS.load(Ordering::SeqCst);
    app.close().expect("closed");
    print!("<allocations {allocations}>");
    std::io::stdout().flush().expect("flushed");
}

fn allocations_of(workload: Workload, transport: Transport) -> String {
    let session = Harness::new(Profile::ghostty())
        // Compact 320×204 surface keeps the test fast.
        .size(20, 6)
        .run(move || count_frames(workload, transport))
        .expect("session starts");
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
