//! Renders the Mandelbrot set with wgpu and prints it inline into terminal scrollback:
//!
//! ```sh
//! cargo run -p tgk-wgpu --example mandelbrot
//! ```
//!
//! An inline canvas claims rows below the cursor and leaves its rendered frame in scrollback
//! after the program exits.

use std::error::Error;
use std::time::Duration;

use tgk::{App, DisplayMode, Options, SurfaceOptions};
use tgk_wgpu::{FORMAT, Gpu, GpuCanvas, wgpu};

const SHADER: &str = r"
@group(0) @binding(0) var<uniform> size: vec4<f32>;

@vertex
fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let corner = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
}

@fragment
fn fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let c = vec2<f32>(-0.65, 0.0) + (position.xy - size.xy * 0.5) / size.y * vec2<f32>(2.6, -2.6);
    var z = vec2<f32>(0.0);
    var steps = 0.0;
    for (var i = 0; i < 300; i++) {
        z = vec2<f32>(z.x * z.x - z.y * z.y, 2.0 * z.x * z.y) + c;
        if dot(z, z) > 256.0 {
            break;
        }
        steps += 1.0;
    }
    if steps >= 300.0 {
        return vec4<f32>(0.0, 0.0, 0.0, 1.0);
    }
    // Smooth iteration bands to avoid harsh color steps, then shade blue to teal.
    let level = steps + 1.0 - log2(log2(dot(z, z)) * 0.5);
    let t = sqrt(level / 300.0);
    let blue = vec3<f32>(0.074, 0.168, 1.0);
    let teal = vec3<f32>(0.04, 0.87, 0.6);
    let color = mix(blue, teal, smoothstep(0.15, 0.6, t)) * smoothstep(0.0, 0.25, t);
    return vec4<f32>(color + vec3<f32>(1.0) * smoothstep(0.55, 1.0, t) * 0.6, 1.0);
}
";

fn main() -> Result<(), Box<dyn Error>> {
    let gpu = Gpu::new()?;
    let mut app = App::open(Options::default())?;
    let cols = app.grid().cols.min(96);
    let mode = DisplayMode::Inline { cols, rows: 18 };
    let mut canvas = GpuCanvas::new(
        &mut app,
        &gpu.device,
        &gpu.queue,
        mode,
        SurfaceOptions::still(),
    )?;
    let frame = canvas.frame(&app)?;
    let module = gpu
        .device
        .create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("mandelbrot"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
    let pipeline = gpu
        .device
        .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("mandelbrot"),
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
    #[expect(clippy::cast_precision_loss, reason = "pixel sizes fit in f32")]
    let size = [frame.size.width as f32, frame.size.height as f32, 0.0, 0.0];
    let uniforms = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("mandelbrot size"),
        size: 16,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let bytes: Vec<u8> = size.into_iter().flat_map(f32::to_ne_bytes).collect();
    gpu.queue.write_buffer(&uniforms, 0, &bytes);
    let bind_group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("mandelbrot size"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: uniforms.as_entire_binding(),
        }],
    });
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
            ..wgpu::RenderPassDescriptor::default()
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.draw(0..3, 0..1);
    }
    canvas.present(&mut app, frame, [encoder.finish()])?;
    // Wait for the terminal to display the frame before exiting so it stays in scrollback.
    app.flush(Duration::from_secs(5))?;
    app.close()?;
    Ok(())
}
