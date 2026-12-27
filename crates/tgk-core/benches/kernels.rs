//! Throughput benchmarks for pixel kernels on a 1600×1000 frame (`cargo bench -p tgk-core`).

use divan::counter::BytesCount;
use divan::{Bencher, black_box};
use tgk_core::kernel::{self, DisplayP3, Downscaler};
use tgk_core::{PixelFormat, PixelSize};

fn main() {
    divan::main();
}

const PIXELS: usize = 1600 * 1000;

/// A deterministic premultiplied BGRA frame in which one pixel in `translucent_every` (if any)
/// is translucent.
fn frame(translucent_every: Option<usize>) -> Vec<u8> {
    let mut state: u32 = 0x2545_f491;
    let mut pixels = vec![0; PIXELS * 4];
    for (index, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let [b, g, r, _] = state.to_le_bytes();
        let alpha = match translucent_every {
            Some(every) if index % every == 0 => 128,
            _ => 255,
        };
        *pixel = [b.min(alpha), g.min(alpha), r.min(alpha), alpha];
    }
    pixels
}

#[divan::bench]
fn premultiplied_bgra_to_rgba_opaque(bencher: Bencher) {
    let src = frame(None);
    let mut dst = vec![0; src.len()];
    bencher
        .counter(BytesCount::new(src.len()))
        .bench_local(|| kernel::premultiplied_bgra_to_rgba(black_box(&src), black_box(&mut dst)));
}

#[divan::bench]
fn premultiplied_bgra_to_rgba_translucent_edges(bencher: Bencher) {
    // One pixel in 64 translucent: antialiased edges over a transparent background.
    let src = frame(Some(64));
    let mut dst = vec![0; src.len()];
    bencher
        .counter(BytesCount::new(src.len()))
        .bench_local(|| kernel::premultiplied_bgra_to_rgba(black_box(&src), black_box(&mut dst)));
}

#[divan::bench]
fn premultiplied_bgra_to_rgba_reference(bencher: Bencher) {
    let src = frame(None);
    let mut dst = vec![0; src.len()];
    bencher.counter(BytesCount::new(src.len())).bench_local(|| {
        kernel::reference::premultiplied_bgra_to_rgba(black_box(&src), black_box(&mut dst))
    });
}

#[divan::bench]
fn bgra_to_rgb(bencher: Bencher) {
    let src = frame(None);
    let mut dst = vec![0; PIXELS * 3];
    bencher
        .counter(BytesCount::new(src.len()))
        .bench_local(|| kernel::bgra_to_rgb(black_box(&src), black_box(&mut dst)));
}

#[divan::bench]
fn rgba_to_rgb(bencher: Bencher) {
    let src = frame(None);
    let mut dst = vec![0; PIXELS * 3];
    bencher
        .counter(BytesCount::new(src.len()))
        .bench_local(|| kernel::rgba_to_rgb(black_box(&src), black_box(&mut dst)));
}

/// Worst-case Display P3 conversion on random noise (no repeated runs).
#[divan::bench]
fn display_p3_noise(bencher: Bencher) {
    let src = straight(&frame(None));
    let mut pixels = src.clone();
    let p3 = DisplayP3::get();
    bencher.counter(BytesCount::new(src.len())).bench_local(|| {
        pixels.copy_from_slice(&src);
        p3.convert_rgba(black_box(&mut pixels));
    });
}

/// Best-case Display P3 conversion on a mostly flat chart-like frame.
#[divan::bench]
fn display_p3_flat(bencher: Bencher) {
    let mut src = vec![0; PIXELS * 4];
    for (index, pixel) in src.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        *pixel = if index % 1600 == 800 {
            [84, 112, 198, 255]
        } else {
            [40, 44, 52, 255]
        };
    }
    let mut pixels = src.clone();
    let p3 = DisplayP3::get();
    bencher.counter(BytesCount::new(src.len())).bench_local(|| {
        pixels.copy_from_slice(&src);
        p3.convert_rgba(black_box(&mut pixels));
    });
}

/// Full-frame damage comparison against an unchanged shadow buffer in 64-pixel blocks.
#[divan::bench]
fn changed_blocks_unchanged_frame(bencher: Bencher) {
    let a = frame(None);
    let b = a.clone();
    let row = 1600 * 4;
    let mut changed = [0_u64; 1];
    bencher.counter(BytesCount::new(a.len())).bench_local(|| {
        let mut count = 0;
        for (a, b) in black_box(&a).chunks(row).zip(black_box(&b).chunks(row)) {
            count += kernel::changed_blocks(a, b, 64 * 4, &mut changed);
        }
        count
    });
}

/// Opaque downscaling across the dynamic-resolution ladder (`0.5` and `0.25` hit box filters;
/// others hit the separable area filter).
#[divan::bench(args = [0.85, 0.7, 0.5, 0.35, 0.25])]
fn downscale_opaque_to_rgb(bencher: Bencher, scale: f64) {
    let src = straight(&frame(None));
    let mut downscaler = Downscaler::new(SIZE, scaled(scale));
    let mut dst = vec![0; pixels(scaled(scale)) * 3];
    bencher.counter(BytesCount::new(src.len())).bench_local(|| {
        downscaler.run_in_bands(
            black_box(&src),
            black_box(&mut dst),
            PixelFormat::Rgb8,
            true,
            1,
        );
    });
}

/// Translucent downscaling (1 in 64 pixels translucent) exercising the alpha-weighted paths.
#[divan::bench(args = [0.7, 0.5])]
fn downscale_translucent_to_rgba(bencher: Bencher, scale: f64) {
    let src = straight(&frame(Some(64)));
    let mut downscaler = Downscaler::new(SIZE, scaled(scale));
    let mut dst = vec![0; pixels(scaled(scale)) * 4];
    bencher.counter(BytesCount::new(src.len())).bench_local(|| {
        downscaler.run_in_bands(
            black_box(&src),
            black_box(&mut dst),
            PixelFormat::Rgba8,
            false,
            1,
        );
    });
}

const SIZE: PixelSize = PixelSize::new(1600, 1000);

/// The frame size at `scale`, rounded.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "scaled sizes of a 1600×1000 frame"
)]
fn scaled(scale: f64) -> PixelSize {
    let side = |length: u32| (f64::from(length) * scale).round() as u32;
    PixelSize::new(side(SIZE.width), side(SIZE.height))
}

fn pixels(size: PixelSize) -> usize {
    usize::try_from(size.area()).expect("a small frame")
}

/// A premultiplied BGRA frame as straight RGBA.
fn straight(bgra: &[u8]) -> Vec<u8> {
    let mut rgba = vec![0; bgra.len()];
    kernel::premultiplied_bgra_to_rgba(bgra, &mut rgba);
    rgba
}
