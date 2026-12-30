# tgk-wgpu

Render [`tgk`](https://docs.rs/tgk) terminal surfaces on the GPU with [wgpu](https://wgpu.rs) on macOS and Linux.

`GpuCanvas` wraps a `tgk` surface backed by a wgpu texture. Each frame, draw into the texture from `GpuCanvas::frame` and call `GpuCanvas::present` to read the pixels back and display them. You can also draw crisp terminal text over the surface with `App::text`.

## Setup

Add `tgk` (without its default `ladybird` feature) and `tgk-wgpu` to your project:

```sh
cargo add tgk --no-default-features
cargo add tgk-wgpu
```

`tgk-wgpu` re-exports `wgpu` as `tgk_wgpu::wgpu` so your types match `GpuCanvas`.

## Example

This program opens a full-screen canvas and clears it to blue (press `Ctrl+Q` to quit):

```rust,no_run
use tgk::{App, DisplayMode, Event, Options, Step, SurfaceOptions};
use tgk_wgpu::{Gpu, GpuCanvas, wgpu};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let gpu = Gpu::new()?;
    let mut app = App::open(Options::default())?;
    let mode = DisplayMode::Fullscreen { chrome_rows: 0 };
    let mut canvas = GpuCanvas::new(
        &mut app,
        &gpu.device,
        &gpu.queue,
        mode,
        SurfaceOptions::default(),
    )?;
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
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLUE),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
                canvas.present(&mut app, frame, [encoder.finish()])?;
            }
            _ => {}
        }
    }
    app.close()?;
    Ok(())
}
```

## Links

- [Rendering with wgpu guide](https://github.com/terminal-graphics/tgk/blob/main/docs/wgpu.md)
- [API documentation](https://docs.rs/tgk-wgpu)
- [Examples](https://github.com/terminal-graphics/tgk/tree/main/crates/tgk-wgpu/examples)
- [Supported terminals](https://github.com/terminal-graphics/tgk#supported-terminals)
- [Repository](https://github.com/terminal-graphics/tgk)

## License

[MIT](https://github.com/terminal-graphics/tgk/blob/main/LICENSE)
