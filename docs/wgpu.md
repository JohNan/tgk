# Rendering with wgpu

This guide is for developers who know [wgpu](https://wgpu.rs) and want to use it in a terminal app. With `tgk-wgpu`, you render a terminal surface much like a window: your shaders draw the pixels, tgk displays them in the terminal, and the terminal can draw crisp text right over them.

## How it works

A `GpuCanvas` is a tgk surface backed by a texture. Each frame, you render into the texture and call `present`. `GpuCanvas` reads the pixels back from the GPU and hands them to tgk. tgk diffs them against the previous frame and sends only what changed: over shared memory locally, or as compressed pixels over SSH.

Presenting waits for the GPU to finish the frame before returning, so there is no extra frame of latency. On an Apple M1 Max, rendering and reading back a 2500 × 1500 frame takes about 1 ms.

## Setup

Add `tgk` and `tgk-wgpu` to your `Cargo.toml`:

```toml
[dependencies]
tgk = { git = "https://github.com/terminal-graphics/tgk", default-features = false }
tgk-wgpu = { git = "https://github.com/terminal-graphics/tgk" }
```

`default-features = false` turns off `tgk`'s `ladybird` web-rendering feature, which a wgpu app doesn't need. Import wgpu via `tgk_wgpu::wgpu` (or depend on the same version in your own `Cargo.toml`) so your wgpu types match `GpuCanvas`.

## Your first canvas

This program fills the terminal with a solid color and prints a line of text over it:

```rust
use tgk::{App, DisplayMode, Event, Options, Rgba8, Step, SurfaceOptions, TextStyle};
use tgk_wgpu::{Gpu, GpuCanvas, wgpu};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let gpu = Gpu::new()?;
    let mut app = App::open(Options::default())?;
    let mode = DisplayMode::Fullscreen { chrome_rows: 0 };
    let mut canvas = GpuCanvas::new(&mut app, &gpu.device, &gpu.queue, mode, SurfaceOptions::default())?;
    app.request_redraw(canvas.surface())?;
    loop {
        match app.next(None)? {
            Step::Exit(_) => break,
            Step::Event(Event::Redraw(_)) => {
                let frame = canvas.frame(&app)?;
                let mut encoder = gpu.device.create_command_encoder(&Default::default());
                encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &frame.view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color { r: 0.01, g: 0.02, b: 0.06, a: 1.0 }),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
                let style = TextStyle::new().fg(Rgba8::WHITE).bold();
                app.text().print(2, 1, "Hello from wgpu", style);
                canvas.present(&mut app, frame, [encoder.finish()])?;
            }
            _ => {}
        }
    }
    app.close()?;
    Ok(())
}
```

`App::open` takes over the terminal and restores it on exit, even if your program panics. Press `Ctrl+Q` to quit. For a fuller example with a shader, animation, and mouse input, see [`hello_gpu`](../crates/tgk-wgpu/examples/hello_gpu.rs):

```sh
cargo run -p tgk-wgpu --example hello_gpu
```

## Drawing frames

Draw when tgk asks. `App::request_redraw` works like winit's `Window::request_redraw`: tgk sends `Event::Redraw` as soon as the surface is ready for another frame (immediately if it's idle, or once the previous frame has been presented). Draw one frame per `Event::Redraw`:

1. Call `canvas.frame(&app)` to get a `GpuFrame` containing the surface's texture, a `TextureView` for it, and its size in device pixels. If the terminal was resized, the texture is recreated at the new size automatically.
2. Record your render passes into `frame.view`.
3. Call `canvas.present(&mut app, frame, commands)` to submit your command buffers, read the pixels back, and present the frame.

Request a redraw whenever something changes: after input or at the end of each frame while animating. tgk sends one automatically when the surface resizes. Requesting a redraw after every frame paces animation to the terminal's frame rate (60 fps by default) without rendering frames that would only be dropped, even when you skip calling `present`. When nothing is moving, don't request a redraw: an idle app renders nothing and uses no CPU. Redraws also pause automatically while the terminal window is hidden.

## Text over your pixels

Fullscreen surfaces sit behind the terminal's text grid. `App::text` returns a `TextLayer` of styled cells drawn on top of them, using the terminal's own font so glyphs render as crisply as normal terminal text. Empty cells and cells with the default background color are transparent, letting your pixels show right through.

```rust
let title = TextStyle::new().fg(Rgba8::opaque(0xe9, 0xed, 0xf3)).bold();
let text = app.text();
text.clear();
text.print(4, 2, "Today", title);
text.print_within(4, 3, 20, "Text cut to fit in twenty columns", TextStyle::new().dim());
```

Text updates made before `present` ship with that frame in a single synchronized update, so text and pixels stay locked together. If you only update text without presenting a frame, tgk writes those cells on their own with no GPU work needed.

To align graphics with text, check `app.cell_size()`, which returns a cell's width and height in device pixels. In a fullscreen canvas, cell `(col, row)` starts at `(col × width, row × height)`, so you can draw a card behind a block of text, a highlight behind a row, or a progress ring beside a number and have everything line up cleanly. If your canvas doesn't start at `(0, 0)` (for example, in a region or below a toolbar), `app.surface_cells(canvas.surface())` returns its cell rectangle, so you can count cells from its top-left corner instead.

Terminal text can't be semi-transparent, though you can fade it in or out by blending its foreground color toward the backdrop over several frames in step with your pixels. Built-in UI chrome (such as tgk's status row and dialogs) draws on top of the text layer.

## Input

Enable input on the canvas with `SurfaceOptions::interactive`:

```rust
let options = SurfaceOptions::default().interactive(true);
let mut canvas = GpuCanvas::new(&mut app, &gpu.device, &gpu.queue, mode, options)?;
```

Events then arrive from `App::next` as `Event::Input(surface, input)`:

- `InputEvent::Key`: key presses, repeats, and releases, along with typed text. (Terminals that don't report key releases still get synthesized releases, so handle actions on press and repeat.)
- `InputEvent::Pointer`: button presses, releases, and movement, with positions in device pixels and click counts for double/triple clicks.
- `InputEvent::Wheel`: scroll deltas, in pixels.
- `InputEvent::Text`: pasted text.

Call `App::set_pointer_shape` to change the cursor (for example, to a pointing hand over a clickable region). By default, tgk handles `Ctrl+Q` (quit), `Ctrl+C` (quit unless there's an active selection), and `Ctrl+Z` (suspend); customize these through `Options::shortcuts`.

## Colors

Frames use `tgk_wgpu::FORMAT` (`Rgba8UnormSrgb`): your shaders output linear colors and the GPU encodes them as sRGB. If you prefer to blend directly in sRGB space (as browsers and design tools do), create an `Rgba8Unorm` view of `frame.texture` and write sRGB values straight into it:

```rust
let view = frame.texture.create_view(&wgpu::TextureViewDescriptor {
    format: Some(wgpu::TextureFormat::Rgba8Unorm),
    ..Default::default()
});
```

To match the user's theme, read the terminal's colors from `app.capabilities().foreground` and `.background`. Fading your backdrop into the terminal background near the edges helps your canvas blend seamlessly into the window padding. On macOS, Ghostty interprets image pixels as Display P3, and tgk converts frames automatically so matching colors look identical in graphics and text.

`GpuCanvas` assumes premultiplied alpha by default. Call `GpuCanvas::set_alpha` with `AlphaMode::Straight` if your shader outputs straight alpha. For opaque frames, either mode gives the same result.

## Damage

By default, tgk diffs the entire frame against the previous one. If you already know which regions changed, pass them to `set_damage` so tgk only inspects and uploads those areas:

```rust
let mut frame = canvas.frame(&app)?;
frame.set_damage([moved_from, moved_to]);
```

GPU rendering and readback still cover the whole texture, so make sure your damage rectangles include every pixel that might have changed. A straightforward approach is to track the bounding boxes of what you drew last frame and mark any added, removed, or moved items as damaged.

## Your own device

`Gpu::new` opens a low-power adapter with all of the adapter's limits and no optional features, while respecting standard wgpu environment variables like `WGPU_BACKEND` and `WGPU_ADAPTER_NAME`. If you need specific features or limits, or want to share a device across renderers, create your own `wgpu::Device` and `wgpu::Queue` and pass them to `GpuCanvas::new`.

## Other display modes

A canvas works in every display mode: `DisplayMode::Region` places it in part of the screen beside your own text, `DisplayMode::Inline` leaves its output in scrollback when your program exits, and `DisplayMode::Embedded` embeds it inside another program's output. A CLI tool can render one inline frame, call `App::flush` to wait for the terminal to display it, and exit, as the [`mandelbrot`](../crates/tgk-wgpu/examples/mandelbrot.rs) example does. Only fullscreen surfaces sit behind the text layer by default. For other modes, pass `SurfaceOptions::default().behind_text()` to place the canvas behind text too.

## Other pixel-pushing frameworks

`GpuCanvas` is a thin wrapper over a handful of `App` calls. Any renderer that produces RGBA pixels (a CPU rasterizer like tiny-skia, or readback from another GPU API) can use the same pattern:

```rust
let surface = app.add_surface(mode, SurfaceOptions::default().interactive(true), None)?;
app.request_redraw(surface)?;
// On Event::Redraw:
let size = app.surface_size(surface).expect("the surface exists");
let mut buffer = FrameBuffer::new(size, PixelFormat::Rgba8, AlphaMode::Premultiplied);
draw(buffer.pixels_mut(), size); // Fill the RGBA pixels.
buffer.damage_mut().set_rect(PixelRect::from_size(size));
app.present(surface, FrameHandle::owned(buffer))?;
```

Everything else in this guide works the same way: `Event::Redraw` paces rendering, `Event::Input` delivers events, and `App::text` draws over your pixels. To avoid allocating a fresh buffer every frame, lease buffers from a `FramePool`. If your renderer runs on a background thread, use `PixelSource` and push frames through its `PixelSender`.

## Troubleshooting

- **"no GPU is available":** wgpu couldn't find a usable adapter. On Linux, install Vulkan drivers or Mesa (which includes the `llvmpipe` software renderer), or set `WGPU_BACKEND=gl` to try OpenGL ES instead.
- **"this terminal lacks Terminal Graphics Protocol support":** tgk requires a terminal that implements the [Terminal Graphics Protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/). See [Terminal compatibility](compatibility.md).
- **Text over the canvas cuts holes in the image inside tmux:** tmux displays graphics via Unicode placeholder cells, so writing to the text layer replaces those cells instead of layering text on top of the pixels.
