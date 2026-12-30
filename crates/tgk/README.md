# tgk

Draw interactive, full-motion graphics in Rust terminal apps on macOS and Linux.

`tgk` manages the terminal session (probing capabilities, switching to raw mode, and restoring the terminal on exit) and streams frames to any terminal that implements the Terminal Graphics Protocol. It handles local and SSH transports, frame pacing, keyboard and mouse input, and a text layer for crisp terminal text over graphics. See [supported terminals](https://github.com/terminal-graphics/tgk#supported-terminals).

## Getting started

Add `tgk` to your project:

```sh
cargo add tgk
```

If you don't need web content (for example, with custom pixels or `tgk-wgpu`), turn off the default `ladybird` feature:

```sh
cargo add tgk --no-default-features
```

This example draws a color gradient inline in the terminal scrollback:

```rust,no_run
use tgk::{
    AlphaMode, App, Fit, FrameBuffer, FrameHandle, Options, PixelFormat, PixelRect, PixelSize,
};

fn main() -> Result<(), tgk::AppError> {
    let size = PixelSize::new(320, 180);
    let mut frame = FrameBuffer::new(size, PixelFormat::Rgba8, AlphaMode::Straight);
    for (i, pixel) in frame.pixels_mut().chunks_exact_mut(4).enumerate() {
        let (x, y) = (i % 320, i / 320);
        pixel.copy_from_slice(&[
            u8::try_from(x * 255 / 319).unwrap_or(u8::MAX),
            u8::try_from(y * 255 / 179).unwrap_or(u8::MAX),
            180,
            255,
        ]);
    }
    frame.damage_mut().set_rect(PixelRect::from_size(size));

    let mut app = App::open(Options::default())?;
    app.show_frame(FrameHandle::owned(frame).view(), Fit::Shrink, None)?;
    app.close()
}
```

## Ways to draw

- **Your own pixels:** Show a one-shot frame with `App::show_frame`, draw on `Event::Redraw` with `App::present`, stream from a background thread with `PixelSource`, or implement `Renderer`.
- **GPU rendering with wgpu:** Pair `tgk` with [`tgk-wgpu`](https://docs.rs/tgk-wgpu) to draw into a wgpu texture each frame and layer terminal text on top. See the [wgpu guide](https://github.com/terminal-graphics/tgk/blob/main/docs/wgpu.md).
- **Web content with Ladybird:** `tgk::ladybird` renders web pages, charts, SVG, and non-PNG images in a separate Ladybird browser process.

### Using `tgk::ladybird`

Web rendering uses the Ladybird runtime that comes with the `tg` command-line app. [Install `tg`](https://github.com/terminal-graphics/tgk#installing-tg) (via Homebrew, `.deb`, or a release archive) so `tg` is on `PATH`, and any app built with `tgk` finds its runtime automatically with no configuration. Keep `tg` and your `tgk` crates in step; on a version mismatch, the error names which side to update.

## Cargo features

| Feature | Default | Description |
|---|---|---|
| `ladybird` | Yes | Enables `tgk::ladybird` for web content and non-PNG images. |
| `png-decode` | No | Enables `tgk::png::decode`, for visual regression tests. |

## Links

- [API documentation](https://docs.rs/tgk)
- [Examples](https://github.com/terminal-graphics/tgk/tree/main/crates/tgk/examples)
- [Supported terminals](https://github.com/terminal-graphics/tgk#supported-terminals)
- [Rendering with wgpu](https://github.com/terminal-graphics/tgk/blob/main/docs/wgpu.md)
- [Repository](https://github.com/terminal-graphics/tgk)

## License

[MIT](https://github.com/terminal-graphics/tgk/blob/main/LICENSE)
