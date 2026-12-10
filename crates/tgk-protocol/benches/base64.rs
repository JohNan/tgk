//! Benchmarks base64 throughput on a 1600x1000 RGBA frame (target: 2 GB/s).
//! Run with `cargo bench -p tgk-protocol`.

use divan::counter::BytesCount;
use divan::{Bencher, black_box};
use tgk_protocol::base64;

fn main() {
    divan::main();
}

/// Generates pseudo-random pixel data (base64 cost is independent of content).
fn frame() -> Vec<u8> {
    let mut state: u32 = 0x2545_f491;
    (0..1600 * 1000 * 4)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state.to_le_bytes()[3]
        })
        .collect()
}

#[divan::bench]
fn encode(bencher: Bencher) {
    let input = frame();
    let mut out = Vec::with_capacity(base64::encoded_len(input.len()));
    bencher
        .counter(BytesCount::new(input.len()))
        .bench_local(|| {
            out.clear();
            base64::encode(black_box(&input), &mut out);
        });
}

#[divan::bench]
fn decode(bencher: Bencher) {
    let mut text = Vec::new();
    base64::encode(&frame(), &mut text);
    let mut out = Vec::with_capacity(text.len());
    bencher
        .counter(BytesCount::new(text.len()))
        .bench_local(|| {
            out.clear();
            base64::decode(black_box(&text), &mut out)
        });
}
