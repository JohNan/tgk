//! Terminal Graphics Kit (`tgk`): interactive, full-motion graphics in the terminal.
//!
//! `tgk` renders rich content (web pages, charts, images, or your own pixel buffers) and streams
//! it into terminals supporting the Terminal Graphics Protocol, complete with keyboard and mouse
//! interaction. This crate provides the presentation engine, surface and display-mode management,
//! the application event loop, and text-cell UI chrome, while re-exporting the supporting crates
//! beneath it.
//!
//! # Quick start
//!
//! [`App`] owns the terminal session: it probes terminal capabilities, switches to raw mode,
//! and restores the terminal cleanly on exit. Use [`App::show_frame`] to print a one-shot
//! image into scrollback, or [`App::add_surface`] to mount a live [`Renderer`] (such as
//! [`PixelSource`] for custom pixels or `ladybird` for web pages) inline, full-screen, in a
//! cell region, or embedded in text output. Drive the session with [`App::next`].
//!
//! Surfaces without an attached renderer accept frames via [`App::present`]: call
//! [`App::request_redraw`] and draw on each [`Event::Redraw`] so rendering stays paced to the
//! terminal. The `tgk-wgpu` crate renders these surfaces with wgpu. Use [`App::text`] to draw
//! styled terminal text over full-screen surfaces via [`TextLayer`]; text updates ship in the
//! same synchronized update as the frame.
//!
//! ```no_run
//! use tgk::{
//!     AlphaMode, App, Fit, FrameBuffer, FrameHandle, Options, PixelFormat, PixelRect, PixelSize,
//! };
//!
//! // Build a 320×180 solid white frame.
//! let size = PixelSize::new(320, 180);
//! let mut picture = FrameBuffer::new(size, PixelFormat::Rgba8, AlphaMode::Straight);
//! picture.pixels_mut().fill(255);
//! picture.damage_mut().set_rect(PixelRect::from_size(size));
//!
//! let mut app = App::open(Options::default())?;
//! app.show_frame(FrameHandle::owned(picture).view(), Fit::Shrink, None)?;
//! app.close()?;
//! # Ok::<(), tgk::AppError>(())
//! ```
//!
//! # Web content
//!
//! The `ladybird` module renders web pages, charts, SVG, and image formats other than PNG using
//! Ladybird, a browser engine that runs in a separate process. Its runtime comes with the `tg`
//! command-line app: [install `tg`](https://github.com/terminal-graphics/tgk#installing-tg) and
//! any app built with `tgk` finds it automatically with no configuration.
//!
//! # Cargo features
//!
//! - `ladybird` (on by default): enables `tgk::ladybird` for web rendering and image decoding.
//!   Apps that do not show web content (such as `tgk-wgpu` apps) can disable it with
//!   `default-features = false`.
//! - `png-decode`: enables `tgk::png::decode` for visual regression tests.
//!
//! # Examples
//!
//! Complete programs live in the repository under [`crates/tgk/examples`][tgk-examples] and
//! [`crates/tgk-wgpu/examples`][wgpu-examples]:
//! - `picture`: renders an image into scrollback
//! - `live_pixels`: animates custom pixels full-screen from a background thread
//! - `embedded_web`: embeds a live web page inside terminal text output
//! - `hello_gpu` and `mandelbrot` (in `tgk-wgpu`): animate a full-screen wgpu shader with text on
//!   top, or render inline into scrollback
//!
//! [tgk-examples]: https://github.com/terminal-graphics/tgk/tree/main/crates/tgk/examples
//! [wgpu-examples]: https://github.com/terminal-graphics/tgk/tree/main/crates/tgk-wgpu/examples

#![cfg_attr(docsrs, feature(doc_cfg))]
// Only the shared-memory mapping module (`shm`) is allowed to use `unsafe`.
#![deny(unsafe_code)]
// Library code must never write directly to stdout or stderr; all terminal output goes through
// tgk's writer.
#![warn(clippy::print_stdout, clippy::print_stderr)]

// Declared first so its logging macros are visible to subsequent modules.
#[macro_use]
pub mod log;
mod app;
mod deflate;
mod encode;
mod ids;
mod image;
mod metrics;
mod palette;
mod pixel_source;
pub mod png;
mod presenter;
mod shadow;
pub mod shared;
mod shm;
mod synthetic;
#[cfg(test)]
#[allow(
    dead_code,
    reason = "a test utility shared by the crates; each uses part of it"
)]
mod test_rng;
#[cfg(test)]
mod test_scene;
mod trace;
mod transport;

pub use crate::app::{
    App, AppError, Clicks, ColorCorrection, DisplayMode, DynamicResolution, Event, Exit, KeyChord,
    Keyboard, Options, RendererId, Shortcuts, Step, SurfaceId, SurfaceOptions, TextLayer,
    TextStyle, Toolbar, ToolbarAction, frame_time,
};
pub use crate::ids::TGK_IDS;
pub use crate::image::{Cells, Fit, ImageError, ImageFile, fit};
pub use crate::metrics::{FrameRecord, Metrics, Summary};
pub use crate::pixel_source::{PixelSender, PixelSource, SendError};
pub use crate::presenter::{Preference, PresentError, Strategy};
pub use crate::synthetic::{SyntheticControl, SyntheticRenderer, Workload};
pub use crate::transport::{Transport, TransportError};
pub use tgk_core::{
    Activity, AlphaMode, Buttons, CellPos, CellRect, CellSize, Choice, ColorScheme, Command,
    ConsoleEntry, ConsoleLevel, Dialog, DialogAnswer, DialogKind, EventSink, FrameBuffer,
    FrameError, FrameHandle, FramePool, FrameView, GridSize, InputEvent, Menu, MenuItem,
    PixelFormat, PixelPoint, PixelRect, PixelSize, PointerEvent, PointerKind, PointerShape,
    Recycle, Region, RegionScratch, Renderer, RendererError, RendererEvent, Rgba8, UserDirectory,
    Viewport, WheelEvent, json, kernel,
};
/// Ladybird web renderer and image decoder (re-exported `tgk-ladybird`, enabled by the `ladybird` feature).
#[cfg(feature = "ladybird")]
pub use tgk_ladybird as ladybird;
/// Terminal Graphics Protocol commands, replies, Unicode placeholders, and escape-sequence
/// tokenizer (re-exported `tgk-protocol`).
pub use tgk_protocol as protocol;
pub use tgk_protocol::sequence::TextAttributes;
/// Terminal session management, raw mode, input parsing, capability probing, and buffered output
/// (re-exported `tgk-term`).
pub use tgk_term as term;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeExamples;
