//! Fuzzes the reference terminal model: verifies arbitrary terminal output never panics and
//! always rasterizes to the expected pixel buffer size.

#![no_main]

use libfuzzer_sys::fuzz_target;
use tgk_protocol::model::{Geometry, Model};

fuzz_target!(|data: &[u8]| {
    // Use the first byte to pick terminal geometry; the rest is terminal output.
    let Some((&settings, output)) = data.split_first() else {
        return;
    };
    let mut model = Model::new(Geometry {
        cols: 4 + u16::from(settings & 0x0f),
        rows: 2 + u16::from(settings >> 4 & 0x07),
        cell_width: 1 + u32::from(settings >> 7) * 3,
        cell_height: 2,
    });
    // Pre-populate virtual shm/file entries (`/a` = `L2E=`, `/b` = `L2I=`, and a temp file) so
    // the fuzzer can exercise file/shm transmission paths.
    let media = model.media_mut();
    media.create_shared_memory("/a", vec![0x80; 64]);
    media.create_file("/b", vec![0x40; 48]);
    media.create_file("/tmp/tty-graphics-protocol/c", vec![0x20; 16]);

    let (first, second) = output.split_at(output.len() / 2);
    model.feed(first);
    let _ = model.rasterize(model.screen_area());
    model.feed(second);
    let geometry = model.geometry();
    let canvas = model.rasterize(model.screen_area());
    let pixels = usize::from(geometry.cols)
        * usize::try_from(geometry.cell_width).unwrap_or(0)
        * usize::from(geometry.rows)
        * usize::try_from(geometry.cell_height).unwrap_or(0);
    assert_eq!(canvas.pixels().len(), pixels * 4);
    for violation in model.violations() {
        drop(violation.to_string());
    }
});
