//! Typed builders and encoders for the [Terminal Graphics Protocol].
//!
//! The module is named after the kitty terminal, which introduced the protocol.
//!
//! [Terminal Graphics Protocol]: https://sw.kovidgoyal.net/kitty/graphics-protocol/
//!
//! Commands combine an [`ImageId`], pixel data and transport ([`Pixels`] / [`Medium`]), an
//! optional [`Placement`], and an action:
//!
//! | Builder | Action | Purpose |
//! |---|---|---|
//! | [`Transmit`] | `a=t`, or `a=T` with a placement | Upload an image, and optionally display it |
//! | [`Query`] | `a=q` | Test whether the terminal can load pixels without storing them |
//! | [`FeatureQuery`] | `a=q,e=…` | Ask which keys of an action the terminal supports |
//! | [`Put`] | `a=p` | Display a previously uploaded image |
//! | [`FrameEdit`] | `a=f` | Update part of an existing image or add an animation frame |
//! | [`Delete`] | `a=d` | Remove placements, images, or animation frames |
//! | [`AnimationControl`] | `a=a` | Start, stop, or step an animation |
//! | [`Compose`] | `a=c` | Copy a rectangle between animation frames |
//!
//! Encoding appends directly to a caller-owned buffer with no extra allocations. Keys are emitted
//! in a deterministic canonical order with default values omitted. Inline pixel payloads are
//! base64-encoded and split into escape sequences of at most 4096 payload bytes per chunk (with
//! every chunk except the last a multiple of 4 bytes); continuation chunks only include `m`, `q`,
//! and `a=f` for frame data.
//!
//! Compression is handled by the caller: use [`Pixels::compressed`] when passing zlib-compressed
//! data (`o=z`). All coordinates in this API are zero-based; commands that use 1-based cell
//! coordinates on the wire (such as cell deletion) convert them during encoding.
//!
//! ```
//! use tgk_protocol::kitty::{ImageId, Medium, Pixels, Placement, PlacementId, Quiet, Transmit};
//!
//! let id = ImageId::new(0x5a00_0042).unwrap();
//! let pixels = Pixels::rgba(2, 1, Medium::Inline(&[255, 0, 0, 255, 0, 0, 255, 255]));
//! let placement = Placement::new().id(PlacementId::ONE).keep_cursor().cells(10, 4);
//! let mut out = Vec::new();
//! Transmit::new(id, pixels)
//!     .display(placement)
//!     .transient()
//!     .quiet(Quiet::ErrorsOnly)
//!     .encode(&mut out);
//! assert_eq!(
//!     out,
//!     b"\x1b_Ga=T,i=1509949506,p=1,s=2,v=1,N=1,c=10,r=4,C=1,q=1;/wAA/wAA//8=\x1b\\"
//! );
//! ```

mod command;
#[cfg(test)]
mod tests;

use std::fmt;
use std::num::NonZeroU32;

pub use self::command::{
    Action, AnimationControl, AnimationState, Compose, Delete, FeatureQuery, FrameEdit, Pixels,
    Placement, Put, Query, Transmit,
};

/// Maximum number of base64 payload bytes in a single chunked graphics escape sequence.
pub const CHUNK_LEN: usize = 4096;

/// Substring required in [`Medium::TempFile`] paths so terminals will read and delete the file.
pub const TEMPORARY_FILE_MARKER: &str = "tty-graphics-protocol";

/// Non-zero image identifier (`i`) chosen by the client to address stored images.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ImageId(NonZeroU32);

impl ImageId {
    /// Creates an `ImageId`, returning `None` if `id` is zero (reserved for "no id").
    #[must_use]
    pub const fn new(id: u32) -> Option<Self> {
        match NonZeroU32::new(id) {
            Some(id) => Some(Self(id)),
            None => None,
        }
    }

    /// Creates an `ImageId` from a [`NonZeroU32`].
    #[must_use]
    pub const fn from_nonzero(id: NonZeroU32) -> Self {
        Self(id)
    }

    /// Returns the raw numeric id.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

impl fmt::Display for ImageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Non-zero placement identifier (`p`).
///
/// Combined with an [`ImageId`], this identifies a specific placement so re-displaying with the
/// same id replaces it instead of creating a duplicate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PlacementId(NonZeroU32);

impl PlacementId {
    /// Placement id `1`, used as the default single placement for an image.
    pub const ONE: Self = Self(NonZeroU32::MIN);

    /// Creates a `PlacementId`, returning `None` if `id` is zero.
    #[must_use]
    pub const fn new(id: u32) -> Option<Self> {
        match NonZeroU32::new(id) {
            Some(id) => Some(Self(id)),
            None => None,
        }
    }

    /// Returns the raw numeric id.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

impl fmt::Display for PlacementId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Pixel data format (`f`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Format {
    /// 24-bit RGB, 3 bytes per pixel (`f=24`).
    Rgb,
    /// 32-bit RGBA with straight alpha, 4 bytes per pixel (`f=32`, protocol default).
    Rgba,
    /// Encoded PNG image whose header supplies its dimensions (`f=100`).
    Png,
}

impl Format {
    /// Returns the wire value for the `f` key.
    #[must_use]
    pub const fn code(self) -> u32 {
        match self {
            Self::Rgb => 24,
            Self::Rgba => 32,
            Self::Png => 100,
        }
    }
}

/// Transport medium used to deliver pixel data to the terminal (`t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Medium<'a> {
    /// Base64-encoded inline in the escape sequence payload (`t=d`, protocol default).
    Inline(&'a [u8]),
    /// POSIX shared-memory object that the terminal reads and unlinks (`t=s`).
    ///
    /// Always sends `size` (`S`) because macOS rounds shared-memory objects up to page boundaries.
    SharedMemory {
        /// Shared-memory object name passed to `shm_open`.
        name: &'a str,
        /// Number of bytes to read from the start of the object.
        size: u32,
    },
    /// Temporary file that the terminal reads and deletes (`t=t`).
    ///
    /// The path must contain [`TEMPORARY_FILE_MARKER`].
    TempFile {
        /// Absolute file path as raw bytes.
        path: &'a [u8],
        /// Optional byte count to read (`S`); reads the whole file when `None`.
        size: Option<u32>,
    },
    /// Regular file that the terminal reads without deleting (`t=f`).
    File {
        /// Absolute file path as raw bytes.
        path: &'a [u8],
        /// Optional byte count to read (`S`); reads the whole file when `None`.
        size: Option<u32>,
    },
}

/// Controls which replies the terminal sends for a command (`q`).
///
/// Terminals only reply to commands that include an [`ImageId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Quiet {
    /// Reply on both success and failure (`q=0`, protocol default).
    #[default]
    Normal,
    /// Reply only on failure (`q=1`).
    ErrorsOnly,
    /// Suppress all replies (`q=2`).
    Silent,
}

impl Quiet {
    /// Returns the wire value for the `q` key.
    #[must_use]
    pub const fn code(self) -> u32 {
        match self {
            Self::Normal => 0,
            Self::ErrorsOnly => 1,
            Self::Silent => 2,
        }
    }
}
