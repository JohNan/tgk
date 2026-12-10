//! Web rendering and image decoding backed by Ladybird.
//!
//! `tgk-ladybird` drives Ladybird through `tgk-ladybird-host`, a small C++ helper process that
//! embeds `LibWebView`. [`LadybirdRenderer`] finds and spawns the host, exchanges control messages
//! over [`protocol`], copies frames out of a shared-memory ring buffer, and communicates with the
//! page through [`Page`] and the injected [`BRIDGE`] script. [`ImageDecoder`] uses a dedicated host
//! process to run Ladybird's sandboxed image decoder.
//!
//! ```no_run
//! use std::sync::mpsc;
//!
//! use tgk_core::{EventSink, PixelSize, Renderer, RendererEvent, Viewport};
//! use tgk_ladybird::{LadybirdOptions, LadybirdRenderer};
//!
//! let mut renderer = LadybirdRenderer::new(&LadybirdOptions::new())?;
//! renderer.page().navigate("https://example.com/")?;
//! let (sender, events) = mpsc::sync_channel(64);
//! let sink = EventSink::new(move |event| sender.send(event).is_ok());
//! renderer.start(Viewport::new(PixelSize::new(800, 600)), sink)?;
//! for event in events {
//!     if let RendererEvent::Frame(frame) = event {
//!         println!("frame: {}", frame.size());
//!     }
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

// Denied rather than forbidden so `ring` can opt in to `unsafe` for shared-memory mapping.
#![deny(unsafe_code)]
// Library code must not write directly to stdout/stderr because the terminal is our display.
#![warn(clippy::print_stdout, clippy::print_stderr)]

mod capture;
mod connection;
mod discovery;
mod error;
mod image;
mod input;
mod manifest;
mod mirror;
pub mod protocol;
mod renderer;
mod ring;
pub mod runtime;
mod session;

pub use crate::capture::{Capture, CaptureError, CaptureOptions, Wait};
pub use crate::discovery::{HostLocation, Origin, locate};
pub use crate::error::LadybirdError;
pub use crate::image::{DecodedImage, ImageDecoder, ImageFrame};
pub use crate::manifest::ManifestError;
pub use crate::renderer::{BRIDGE, HostInfo, LadybirdOptions, LadybirdRenderer, Page};
