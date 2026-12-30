//! Terminal session management: raw mode, capability probing, input decoding, and output.
//!
//! `tgk-term` manages the lifecycle of an interactive terminal session: opening the tty, switching
//! to raw mode, tracking terminal modes on an undo stack, decoding input on a dedicated reader
//! thread, probing terminal capabilities, and serializing output through a single writer thread.
//! Terminal state is restored across normal exit, panics, and termination signals.
//!
//! [`Terminal`] owns the live session, [`Capabilities`] holds what the startup probe discovered,
//! and [`TermEvent`] delivers input, replies, signals, and write confirmations to an [`EventSink`].
//!
//! Most apps should use [`tgk`](https://docs.rs/tgk), which re-exports this crate as `tgk::term`.

#![cfg_attr(docsrs, feature(doc_cfg))]
#![forbid(unsafe_code)]
// Library code must not write directly to stdout or stderr; all terminal output goes through tgk's writer.
#![warn(clippy::print_stdout, clippy::print_stderr)]

mod capabilities;
mod event;
#[cfg(feature = "harness")]
pub mod harness;
pub mod input;
mod mode;
mod mouse;
mod probe;
mod reader;
mod restore;
mod signal;
mod terminal;
#[cfg(test)]
#[allow(
    dead_code,
    reason = "a test utility shared by the crates; each uses part of it"
)]
mod test_rng;
mod tty;
mod writer;

pub use crate::capabilities::{
    Capabilities, Environment, GhosttyApp, Graphics, ImageUpdates, KeyboardSupport, PROBED_MODES,
    ProbeReport, Report, Tmux, Tone, Transport,
};
pub use crate::event::{BatchId, EventSink, Signal, TermEvent};
pub use crate::mode::Mode;
pub use crate::mouse::{MouseEvent, MouseKind, MousePosition, ScrollDirection};
pub use crate::terminal::{OpenError, Options, Terminal};
pub use crate::tty::{TtyError, TtySource, WindowSize, controlling_window_size};
pub use crate::writer::{Batch, TrySubmitError, WriteError};
// Shared key and mouse button types re-exported from tgk-core.
pub use tgk_core::{
    Key, KeyEvent, KeyKind, KeypadKey, MediaKey, ModifierKey, Modifiers, MouseButton,
};
