//! Renders a live animated pixel buffer fullscreen from a background thread. Press `F12` for
//! the performance HUD or `Ctrl+Q` to quit:
//!
//! ```sh
//! cargo run -p tgk --example live_pixels
//! ```
//!
//! Uses [`PixelSource`] and [`PixelSender`] to push RGBA frames from a worker thread while `tgk`
//! handles pacing, flow control, and adaptive resolution over slow links.

use std::thread;
use std::time::{Duration, Instant};

use tgk::{
    AlphaMode, App, AppError, DisplayMode, FrameBuffer, FrameHandle, Options, PixelFormat,
    PixelRect, PixelSender, PixelSize, PixelSource, SendError, Step, SurfaceOptions,
};

/// Renders concentric animated ripples orbiting the center of the frame.
fn draw(size: PixelSize, seconds: f64) -> FrameHandle {
    let mut frame = FrameBuffer::new(size, PixelFormat::Rgba8, AlphaMode::Straight);
    let (width, height) = (f64::from(size.width), f64::from(size.height));
    let center = (
        width * (0.5 + 0.25 * seconds.cos()),
        height * (0.5 + 0.25 * seconds.sin()),
    );
    let columns = size.width as usize;
    for (index, pixel) in frame
        .pixels_mut()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .enumerate()
    {
        #[expect(clippy::cast_precision_loss, reason = "pixel coordinates are small")]
        let (x, y) = ((index % columns) as f64, (index / columns) as f64);
        let distance = (x - center.0).hypot(y - center.1);
        let wave = (distance / 12.0 - seconds * 4.0).sin() * 0.5 + 0.5;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "levels between 0 and 255"
        )]
        let level = |value: f64| (value.clamp(0.0, 1.0) * 255.0) as u8;
        *pixel = [level(wave), level(x / width), level(1.0 - wave), 255];
    }
    frame.damage_mut().set_rect(PixelRect::from_size(size));
    FrameHandle::owned(frame)
}

/// Renders frames at ~60 fps until the surface is closed.
fn animate(sender: &PixelSender) {
    let start = Instant::now();
    loop {
        if let Some(viewport) = sender.viewport() {
            let frame = draw(viewport.size, start.elapsed().as_secs_f64());
            if sender.send(frame) == Err(SendError::Stopped) {
                return;
            }
        }
        thread::sleep(Duration::from_millis(16));
    }
}

fn main() -> Result<(), AppError> {
    let mut app = App::open(Options::default())?;
    let (source, sender) = PixelSource::new();
    app.add_surface(
        DisplayMode::Fullscreen { chrome_rows: 1 },
        SurfaceOptions::default(),
        Some(Box::new(source)),
    )?;
    app.set_status("Live pixels · F12 HUD · Ctrl+Q quit");
    let drawer = thread::spawn(move || animate(&sender));
    while !matches!(app.next(None)?, Step::Exit(_)) {}
    app.close()?;
    drawer.join().expect("render thread panicked");
    Ok(())
}
