//! Generates a gradient image in memory and prints it inline into the terminal scrollback,
//! shrinking it to fit the terminal width if needed:
//!
//! ```sh
//! cargo run -p tgk --example picture
//! ```

use tgk::{
    AlphaMode, App, AppError, Fit, FrameBuffer, FrameHandle, Options, PixelFormat, PixelRect,
    PixelSize,
};

fn main() -> Result<(), AppError> {
    // Build a 640×360 RGB gradient.
    let size = PixelSize::new(640, 360);
    let mut picture = FrameBuffer::new(size, PixelFormat::Rgba8, AlphaMode::Straight);
    let width = size.width as usize;
    for (index, pixel) in picture
        .pixels_mut()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .enumerate()
    {
        let (x, y) = (index % width, index / width);
        let level =
            |value: usize, range: usize| u8::try_from(value * 255 / range).unwrap_or(u8::MAX);
        let middle = 320_usize.abs_diff(x) + 180_usize.abs_diff(y);
        *pixel = [level(x, 639), level(y, 359), 255 - level(middle, 500), 255];
    }
    picture.damage_mut().set_rect(PixelRect::from_size(size));
    let picture = FrameHandle::owned(picture);

    let mut app = App::open(Options::default())?;
    app.show_frame(picture.view(), Fit::Shrink, None)?;
    app.close()
}
