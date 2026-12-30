//! Escape sequences and protocol codecs for terminal graphics.
//!
//! `tgk-protocol` handles all the bytes `tgk` exchanges with a terminal: typed builders for
//! Terminal Graphics Protocol commands, Unicode placeholders, and other control sequences, parsers
//! for terminal replies, and an optional in-memory terminal model for testing.
//!
//! Most apps should use [`tgk`](https://docs.rs/tgk), which re-exports this crate as
//! `tgk::protocol`.

#![cfg_attr(docsrs, feature(doc_cfg))]
#![forbid(unsafe_code)]
// Library code must not write directly to stdout or stderr; all terminal output goes through tgk's writer.
#![warn(clippy::print_stdout, clippy::print_stderr)]

pub mod base64;
mod encode;
pub mod kitty;
#[cfg(feature = "model")]
pub mod model;
pub mod parser;
pub mod placeholder;
pub mod reply;
mod scan;
pub mod sequence;
#[cfg(test)]
#[allow(
    dead_code,
    reason = "a test utility shared by the crates; each uses part of it"
)]
mod test_rng;
