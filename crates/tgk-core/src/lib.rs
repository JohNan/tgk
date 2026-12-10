//! Shared core types for `tgk`.
//!
//! `tgk-core` defines the common vocabulary used across all `tgk` crates and renderers:
//! pixel and cell geometry, damage regions, colors, pixel formats and conversion kernels,
//! frame buffers and pools, the [`Renderer`] trait, input events, renderer events, and UI
//! requests such as menus and dialogs.
//!
//! Renderers depend on this lightweight crate instead of the full `tgk` engine, which also
//! allows the `tgk` facade to re-export renderers without circular dependencies. This crate
//! performs no I/O and only reads environment variables to locate [`UserDirectory`] paths.

#![forbid(unsafe_code)]
// Library code must never write directly to stdout or stderr because the terminal is the display
// surface; all terminal output goes through tgk's writer.
#![warn(clippy::print_stdout, clippy::print_stderr)]

mod color;
mod directory;
mod frame;
mod geometry;
mod input;
pub mod json;
pub mod kernel;
pub mod parallel;
mod pixel;
mod region;
mod renderer;
#[cfg(test)]
#[allow(
    dead_code,
    reason = "a test utility shared by the crates; each uses part of it"
)]
mod test_rng;
mod ui;

pub use crate::color::{ColorScheme, Rgba8};
pub use crate::directory::UserDirectory;
pub use crate::frame::{FrameBuffer, FrameError, FrameHandle, FramePool, FrameView, Recycle};
pub use crate::geometry::{
    CellPos, CellRect, CellSize, GridSize, PixelPoint, PixelRect, PixelSize,
};
pub use crate::input::{
    Buttons, InputEvent, Key, KeyEvent, KeyKind, KeypadKey, MediaKey, ModifierKey, Modifiers,
    MouseButton, PointerEvent, PointerKind, WheelEvent,
};
pub use crate::pixel::{AlphaMode, PixelFormat};
pub use crate::region::{Region, RegionScratch};
pub use crate::renderer::{
    Activity, ConsoleEntry, ConsoleLevel, EventSink, Renderer, RendererError, RendererEvent,
    Viewport,
};
pub use crate::ui::{
    Choice, Command, Dialog, DialogAnswer, DialogKind, Menu, MenuItem, PointerShape,
};
