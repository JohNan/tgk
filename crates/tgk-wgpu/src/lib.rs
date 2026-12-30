//! Render tgk surfaces with [wgpu](https://wgpu.rs).
//!
//! `tgk-wgpu` lets a terminal app draw on the GPU much like a windowed app. A [`GpuCanvas`] wraps
//! a tgk surface backed by a texture: each frame, render into the texture from
//! [`GpuCanvas::frame`], then call [`GpuCanvas::present`]. The canvas reads the pixels back and
//! hands them to tgk, which handles damage tracking, pacing, and adaptive resolution.
//!
//! Request redraws with [`App::request_redraw`] and render in response to
//! [`Event::Redraw`](tgk::Event::Redraw) so animation stays paced to the terminal. Pair a canvas
//! with [`TextLayer`](tgk::TextLayer) to draw crisp terminal text over your pixels; text updates
//! ship in the same synchronized update as the frame.
//!
//! For a walkthrough and more examples, see the
//! [wgpu guide](https://github.com/terminal-graphics/tgk/blob/main/docs/wgpu.md).
//!
//! # Example
//!
//! ```no_run
//! use tgk::{App, DisplayMode, Event, Options, Step, SurfaceOptions};
//! use tgk_wgpu::{Gpu, GpuCanvas, wgpu};
//!
//! let gpu = Gpu::new()?;
//! let mut app = App::open(Options::default())?;
//! let mode = DisplayMode::Fullscreen { chrome_rows: 0 };
//! let mut canvas = GpuCanvas::new(&mut app, &gpu.device, &gpu.queue, mode, SurfaceOptions::default())?;
//! app.request_redraw(canvas.surface())?;
//! loop {
//!     match app.next(None)? {
//!         Step::Exit(_) => break,
//!         Step::Event(Event::Redraw(_)) => {
//!             let frame = canvas.frame(&app)?;
//!             let mut encoder = gpu.device.create_command_encoder(&Default::default());
//!             encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
//!                 color_attachments: &[Some(wgpu::RenderPassColorAttachment {
//!                     view: &frame.view,
//!                     depth_slice: None,
//!                     resolve_target: None,
//!                     ops: wgpu::Operations {
//!                         load: wgpu::LoadOp::Clear(wgpu::Color::BLUE),
//!                         store: wgpu::StoreOp::Store,
//!                     },
//!                 })],
//!                 ..Default::default()
//!             });
//!             canvas.present(&mut app, frame, [encoder.finish()])?;
//!         }
//!         _ => {}
//!     }
//! }
//! app.close()?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

#![forbid(unsafe_code)]
// Library code must never write directly to stdout or stderr because the terminal is the display
// surface.
#![warn(clippy::print_stdout, clippy::print_stderr)]

use std::fmt;
use std::future::Future;
use std::pin::pin;
use std::sync::mpsc;
use std::task::{Context, Poll, Waker};

use tgk::{
    AlphaMode, App, AppError, DisplayMode, FrameBuffer, FrameError, FrameHandle, FramePool,
    FrameView, PixelFormat, PixelRect, PixelSize, RegionScratch, SurfaceId, SurfaceOptions,
};
/// Re-exported `wgpu` crate so callers share the exact same version as `tgk-wgpu`.
pub use wgpu;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeExamples;

/// Texture format used by [`GpuCanvas`] frames: 8-bit RGBA with sRGB encoding.
///
/// Shaders output linear colors, and the GPU encodes them as sRGB on write. Frame textures also
/// allow [`wgpu::TextureFormat::Rgba8Unorm`] views if you prefer to write already-encoded sRGB
/// values directly.
pub const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

/// Pool capacity: one frame waiting to present while the next is read back.
const POOLED_FRAMES: usize = 2;

/// Headless GPU device and queue for rendering terminal surfaces.
#[derive(Debug, Clone)]
pub struct Gpu {
    /// Adapter the device was opened on.
    pub adapter: wgpu::Adapter,
    /// Device for creating textures, pipelines, and command encoders.
    pub device: wgpu::Device,
    /// Queue for submitting command buffers.
    pub queue: wgpu::Queue,
}

impl Gpu {
    /// Opens a headless GPU, preferring a low-power adapter and falling back to software rendering
    /// if no hardware adapter is available.
    ///
    /// The device enables all limits supported by the adapter and no optional features. To pick
    /// custom features or limits, create your own [`wgpu::Device`] and pass it to
    /// [`GpuCanvas::new`]. Standard wgpu environment variables (`WGPU_BACKEND`, `WGPU_POWER_PREF`,
    /// `WGPU_ADAPTER_NAME`) override these defaults.
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::NoAdapter`] if no usable GPU is found, or [`GpuError::NoDevice`] if
    /// opening the device fails.
    pub fn new() -> Result<Self, GpuError> {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let options = |force_fallback_adapter| wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::from_env()
                .unwrap_or(wgpu::PowerPreference::LowPower),
            force_fallback_adapter,
            ..Default::default()
        };
        let adapter = block_on(wgpu::util::initialize_adapter_from_env(&instance, None))
            .or_else(|_| block_on(instance.request_adapter(&options(false))))
            .or_else(|_| block_on(instance.request_adapter(&options(true))))
            .map_err(GpuError::NoAdapter)?;
        let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("tgk-wgpu"),
            required_limits: adapter.limits(),
            ..Default::default()
        }))
        .map_err(GpuError::NoDevice)?;
        Ok(Self {
            adapter,
            device,
            queue,
        })
    }
}

/// A tgk surface rendered with wgpu.
///
/// Each frame, call [`GpuCanvas::frame`] to get a texture sized to the surface, record your
/// render passes into it, and pass it to [`GpuCanvas::present`]. Input for an interactive canvas
/// arrives from [`App::next`] as [`Event::Input`](tgk::Event::Input), with pointer coordinates
/// in the surface's device pixels.
///
/// [`present`](Self::present) waits for the GPU to finish and reads the pixels back before
/// returning, avoiding an extra frame of latency.
#[derive(Debug)]
pub struct GpuCanvas {
    surface: SurfaceId,
    device: wgpu::Device,
    queue: wgpu::Queue,
    target: Option<Target>,
    pool: FramePool,
    alpha: AlphaMode,
    /// Reused to set each frame's damage without allocating.
    scratch: RegionScratch,
}

/// Backing render texture and staging buffer for readback.
#[derive(Debug)]
struct Target {
    size: PixelSize,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    readback: wgpu::Buffer,
    /// Byte stride between rows in `readback`, aligned to wgpu's copy requirements.
    stride: u32,
}

/// A frame ready to render into, returned by [`GpuCanvas::frame`].
#[derive(Debug)]
pub struct GpuFrame {
    /// Render target texture in [`FORMAT`], sized to the surface.
    pub texture: wgpu::Texture,
    /// Whole-texture view for a render pass color attachment.
    pub view: wgpu::TextureView,
    /// Frame size in device pixels.
    pub size: PixelSize,
    readback: wgpu::Buffer,
    stride: u32,
    damage: Option<Vec<PixelRect>>,
}

impl GpuFrame {
    /// Limits change detection to `rects`, so tgk only compares and uploads those regions.
    ///
    /// Without calling this, the entire frame is treated as damaged.
    pub fn set_damage(&mut self, rects: impl IntoIterator<Item = PixelRect>) {
        let frame = PixelRect::from_size(self.size);
        let damage = self.damage.get_or_insert_default();
        damage.clear();
        damage.extend(
            rects
                .into_iter()
                .filter_map(|rect| rect.intersection(frame)),
        );
    }
}

impl GpuCanvas {
    /// Adds a surface to `app` in `mode`, rendered using `device` and `queue`.
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::App`] if adding the surface fails; see [`App::add_surface`].
    pub fn new(
        app: &mut App,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        mode: DisplayMode,
        options: SurfaceOptions,
    ) -> Result<Self, GpuError> {
        let surface = app.add_surface(mode, options, None)?;
        Ok(Self {
            surface,
            device: device.clone(),
            queue: queue.clone(),
            target: None,
            pool: FramePool::new(POOLED_FRAMES),
            alpha: AlphaMode::Premultiplied,
            scratch: RegionScratch::default(),
        })
    }

    /// Returns the canvas's [`SurfaceId`], for [`App::request_redraw`] and other [`App`] methods.
    #[must_use]
    pub fn surface(&self) -> SurfaceId {
        self.surface
    }

    /// Sets the alpha mode of rendered frames: [`AlphaMode::Premultiplied`] (the default) or
    /// [`AlphaMode::Straight`]. Opaque frames look identical either way.
    pub fn set_alpha(&mut self, alpha: AlphaMode) {
        self.alpha = alpha;
    }

    /// Returns a frame sized to the canvas's current surface in `app`.
    ///
    /// Render and present one frame before requesting the next. If the surface has been resized,
    /// the texture and readback buffer are recreated automatically at the new size.
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::App`] if the surface has been removed.
    pub fn frame(&mut self, app: &App) -> Result<GpuFrame, GpuError> {
        let size = app
            .surface_size(self.surface)
            .ok_or(AppError::NoSurface(self.surface))?;
        let size = PixelSize::new(size.width.max(1), size.height.max(1));
        let target = match self.target.take() {
            Some(target) if target.size == size => target,
            _ => Target::new(&self.device, size),
        };
        let frame = GpuFrame {
            texture: target.texture.clone(),
            view: target.view.clone(),
            size,
            readback: target.readback.clone(),
            stride: target.stride,
            damage: None,
        };
        self.target = Some(target);
        Ok(frame)
    }

    /// Submits `commands` for `frame`, reads the rendered pixels back, and presents them on the
    /// canvas's surface.
    ///
    /// Any [`TextLayer`](tgk::TextLayer) changes made since the last frame are presented together
    /// with this frame in one synchronized update.
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::Wait`] or [`GpuError::Readback`] if waiting for or reading back from
    /// the GPU fails, or [`GpuError::App`] if the surface has been removed.
    pub fn present(
        &mut self,
        app: &mut App,
        frame: GpuFrame,
        commands: impl IntoIterator<Item = wgpu::CommandBuffer>,
    ) -> Result<(), GpuError> {
        let picture = self.read_back(frame, commands)?;
        app.present(self.surface, picture)?;
        Ok(())
    }

    fn read_back(
        &mut self,
        frame: GpuFrame,
        commands: impl IntoIterator<Item = wgpu::CommandBuffer>,
    ) -> Result<FrameHandle, GpuError> {
        let GpuFrame {
            texture,
            size,
            readback,
            stride,
            damage,
            ..
        } = frame;
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("tgk-wgpu readback"),
            });
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: None,
                },
            },
            texture.size(),
        );
        let submission = self
            .queue
            .submit(commands.into_iter().chain([encoder.finish()]));
        let (sender, mapped) = mpsc::sync_channel(1);
        let slice = readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |result| {
            // The receiver waits below; it only drops early if polling fails.
            let _ = sender.send(result);
        });
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: submission,
                timeout: None,
            })
            .map_err(GpuError::Wait)?;
        mapped
            .try_recv()
            .map_err(|_| GpuError::Readback("GPU did not map the readback buffer".to_owned()))?
            .map_err(|error| GpuError::Readback(error.to_string()))?;
        let mut buffer = self.pool.take();
        buffer.reset(size, PixelFormat::Rgba8, self.alpha);
        let pixels = slice
            .get_mapped_range()
            .map_err(|error| GpuError::Readback(error.to_string()))?;
        copy_rows(&pixels, stride, &mut buffer)
            .map_err(|error| GpuError::Readback(error.to_string()))?;
        drop(pixels);
        readback.unmap();
        match damage {
            Some(rects) => buffer.damage_mut().set_rects(rects, &mut self.scratch),
            None => buffer.damage_mut().set_rect(PixelRect::from_size(size)),
        }
        Ok(self.pool.lease(buffer))
    }
}

impl Target {
    fn new(device: &wgpu::Device, size: PixelSize) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("tgk-wgpu frame"),
            size: wgpu::Extent3d {
                width: size.width,
                height: size.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[wgpu::TextureFormat::Rgba8Unorm],
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let stride = padded_stride(size.width);
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("tgk-wgpu readback"),
            size: u64::from(stride) * u64::from(size.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        Self {
            size,
            texture,
            view,
            readback,
            stride,
        }
    }
}

fn padded_stride(width: u32) -> u32 {
    (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
}

/// Copies wgpu's row-padded readback bytes into tightly packed rows in `buffer`.
fn copy_rows(mapped: &[u8], stride: u32, buffer: &mut FrameBuffer) -> Result<(), FrameError> {
    let view = FrameView::new(
        mapped,
        buffer.size(),
        stride as usize,
        buffer.format(),
        buffer.alpha(),
    )?;
    for y in 0..view.size().height {
        buffer.row_mut(y).copy_from_slice(view.row(y));
    }
    Ok(())
}

/// Polls a wgpu future to completion. Native wgpu futures resolve on the first poll.
fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
        std::thread::yield_now();
    }
}

/// Error returned when opening a GPU or presenting a [`GpuCanvas`].
#[derive(Debug)]
#[non_exhaustive]
pub enum GpuError {
    /// No usable GPU adapter was found.
    NoAdapter(wgpu::RequestAdapterError),
    /// Opening a device on the chosen adapter failed.
    NoDevice(wgpu::RequestDeviceError),
    /// Waiting for the GPU to finish rendering failed.
    Wait(wgpu::PollError),
    /// Reading a rendered frame back from the GPU failed.
    Readback(String),
    /// Adding the surface or presenting a frame to tgk failed.
    App(AppError),
}

impl fmt::Display for GpuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoAdapter(error) => write!(f, "no GPU is available: {error}"),
            Self::NoDevice(error) => write!(f, "failed to open GPU device: {error}"),
            Self::Wait(error) => write!(f, "failed waiting for GPU: {error}"),
            Self::Readback(reason) => write!(f, "failed to read frame back from GPU: {reason}"),
            Self::App(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for GpuError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NoAdapter(error) => Some(error),
            Self::NoDevice(error) => Some(error),
            Self::Wait(error) => Some(error),
            Self::App(error) => Some(error),
            Self::Readback(_) => None,
        }
    }
}

impl From<AppError> for GpuError {
    fn from(error: AppError) -> Self {
        Self::App(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_are_padded_to_the_copy_alignment() {
        assert_eq!(padded_stride(1), 256);
        assert_eq!(padded_stride(64), 256);
        assert_eq!(padded_stride(65), 512);
        assert_eq!(padded_stride(2500), 10_240);
    }

    #[test]
    fn padded_rows_are_copied_without_their_padding() {
        let mut buffer = FrameBuffer::new(
            PixelSize::new(2, 3),
            PixelFormat::Rgba8,
            AlphaMode::Premultiplied,
        );
        let stride = 12;
        let mapped: Vec<u8> = (0..36).collect();
        copy_rows(&mapped, stride, &mut buffer).expect("the rows fit");
        assert!(copy_rows(&mapped[..31], stride, &mut buffer).is_err());
        let rows: Vec<&[u8]> = buffer.pixels().chunks(8).collect();
        assert_eq!(rows[0], &mapped[0..8]);
        assert_eq!(rows[1], &mapped[12..20]);
        assert_eq!(rows[2], &mapped[24..32]);
    }

    #[test]
    fn declared_damage_is_clipped_to_the_frame() {
        let gpu = match Gpu::new() {
            Ok(gpu) => gpu,
            Err(error) => {
                // Headless CI machines may have no GPU adapter at all.
                assert!(matches!(error, GpuError::NoAdapter(_)), "{error}");
                return;
            }
        };
        let target = Target::new(&gpu.device, PixelSize::new(10, 10));
        let mut frame = GpuFrame {
            texture: target.texture,
            view: target.view,
            size: target.size,
            readback: target.readback,
            stride: target.stride,
            damage: None,
        };
        frame.set_damage([PixelRect::new(5, 5, 10, 10), PixelRect::new(20, 20, 1, 1)]);
        assert_eq!(frame.damage, Some(vec![PixelRect::new(5, 5, 5, 5)]));
    }
}
