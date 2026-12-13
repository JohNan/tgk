//! Animates a full-screen wgpu shader with terminal text layered on top. Move the mouse to steer
//! the light, and press `q` to quit:
//!
//! ```sh
//! cargo run -p tgk-wgpu --example hello_gpu
//! ```
//!
//! Each [`Event::Redraw`] renders one frame and requests the next, pacing the animation to the
//! terminal's frame rate while updating the text layer in lockstep.

use std::error::Error;
use std::time::Instant;

use tgk::{
    App, DisplayMode, Event, InputEvent, Options, PointerKind, Rgba8, Step, SurfaceOptions,
    TextStyle,
};
use tgk_wgpu::{FORMAT, Gpu, GpuCanvas, wgpu};

const SHADER: &str = r"
struct Scene {
    size: vec2<f32>,
    light: vec2<f32>,
    time: f32,
}

@group(0) @binding(0) var<uniform> scene: Scene;

@vertex
fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let corner = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
}

@fragment
fn fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let uv = position.xy / scene.size;
    let wave = sin(uv.x * 6.0 + scene.time) * cos(uv.y * 4.0 - scene.time * 0.7);
    let base = mix(vec3<f32>(0.004, 0.006, 0.02), vec3<f32>(0.006, 0.03, 0.06), uv.y + wave * 0.1);
    let reach = length((position.xy - scene.light) / scene.size.y);
    let glow = vec3<f32>(0.03, 0.09, 0.3) * exp(-reach * reach * 10.0);
    return vec4<f32>(base + glow, 1.0);
}
";

/// Uniform data laid out to match `Scene` in the WGSL shader (padded to 16 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
struct Scene {
    size: [f32; 2],
    light: [f32; 2],
    time: f32,
    padding: [f32; 3],
}

impl Scene {
    fn bytes(&self) -> Vec<u8> {
        [self.size, self.light]
            .into_iter()
            .flatten()
            .chain([self.time])
            .chain(self.padding)
            .flat_map(f32::to_ne_bytes)
            .collect()
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let gpu = Gpu::new()?;
    let mut app = App::open(Options::default())?;
    let mut canvas = GpuCanvas::new(
        &mut app,
        &gpu.device,
        &gpu.queue,
        DisplayMode::Fullscreen { chrome_rows: 0 },
        SurfaceOptions::default().interactive(true),
    )?;
    let (pipeline, uniforms, bind_group) = pipeline(&gpu.device);
    let started = Instant::now();
    let mut light = None;
    app.request_redraw(canvas.surface())?;
    loop {
        match app.next(None)? {
            Step::Exit(_) => break,
            Step::Event(Event::Input(_, InputEvent::Key(key)))
                if key.text.as_deref() == Some("q") =>
            {
                break;
            }
            Step::Event(Event::Input(_, InputEvent::Pointer(pointer))) => {
                if pointer.kind == PointerKind::Move {
                    light = Some(pointer.position);
                }
            }
            Step::Event(Event::Redraw(surface)) => {
                let frame = canvas.frame(&app)?;
                #[expect(clippy::cast_precision_loss, reason = "pixel sizes fit in f32")]
                let size = [frame.size.width as f32, frame.size.height as f32];
                #[expect(clippy::cast_precision_loss, reason = "pixel positions fit in f32")]
                let light = light.map_or([size[0] / 2.0, size[1] / 2.0], |at| {
                    [at.x as f32, at.y as f32]
                });
                let scene = Scene {
                    size,
                    light,
                    time: started.elapsed().as_secs_f32(),
                    padding: [0.0; 3],
                };
                gpu.queue.write_buffer(&uniforms, 0, &scene.bytes());
                let mut encoder = gpu
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
                {
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &frame.view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        ..Default::default()
                    });
                    pass.set_pipeline(&pipeline);
                    pass.set_bind_group(0, &bind_group, &[]);
                    pass.draw(0..3, 0..1);
                }
                write_text(&mut app, started);
                canvas.present(&mut app, frame, [encoder.finish()])?;
                app.request_redraw(surface)?;
            }
            _ => {}
        }
    }
    app.close()?;
    Ok(())
}

fn write_text(app: &mut App, started: Instant) {
    let grid = app.text().size();
    let title = "Hello from wgpu";
    let hint = format!(
        "{:.1} s · move the mouse · q quits",
        started.elapsed().as_secs_f32()
    );
    let center = |text: &str| grid.cols.saturating_sub(tgk::TextLayer::width_of(text)) / 2;
    let text = app.text();
    text.clear();
    let row = grid.rows / 2;
    let white = TextStyle::new().fg(Rgba8::WHITE).bold();
    text.print(center(title), row.saturating_sub(1), title, white);
    let muted = TextStyle::new().fg(Rgba8::opaque(0x9a, 0xb4, 0xd4));
    text.print(center(&hint), row + 1, &hint, muted);
}

fn pipeline(device: &wgpu::Device) -> (wgpu::RenderPipeline, wgpu::Buffer, wgpu::BindGroup) {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("hello_gpu"),
        source: wgpu::ShaderSource::Wgsl(SHADER.into()),
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("hello_gpu"),
        layout: None,
        vertex: wgpu::VertexState {
            module: &module,
            entry_point: Some("vertex"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some("fragment"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(FORMAT.into())],
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    });
    let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("hello_gpu scene"),
        size: std::mem::size_of::<Scene>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("hello_gpu scene"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: uniforms.as_entire_binding(),
        }],
    });
    (pipeline, uniforms, bind_group)
}
