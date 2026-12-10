//! Sandboxed image decoding backed by Ladybird.
//!
//! Supports all still and animated image formats Ladybird understands without linking image codecs
//! into `tgk` or parsing untrusted files in-process.

use std::num::NonZeroU32;
use std::time::Duration;

use tgk_core::{FrameBuffer, PixelSize};

use crate::discovery::HostLocation;
use crate::error::LadybirdError;
use crate::renderer::LadybirdOptions;
use crate::session::Session;

const DECODE_TIMEOUT: Duration = Duration::from_secs(30);

/// A single decoded image frame and its display duration.
#[derive(Debug)]
pub struct ImageFrame {
    /// Pixel buffer in tightly packed BGRA format.
    pub buffer: FrameBuffer,
    /// How long to show this frame before advancing; zero for still images.
    pub duration: Duration,
}

/// A decoded still or animated image.
#[derive(Debug)]
pub struct DecodedImage {
    frames: Vec<ImageFrame>,
    loops: Option<NonZeroU32>,
}

impl DecodedImage {
    pub(crate) fn new(frames: Vec<ImageFrame>, loops: u32) -> Self {
        Self {
            frames,
            loops: NonZeroU32::new(loops),
        }
    }

    /// Dimensions of the image in pixels (all frames share the same size).
    #[must_use]
    pub fn size(&self) -> PixelSize {
        self.frames[0].buffer.size()
    }

    /// All decoded frames (always non-empty).
    #[must_use]
    pub fn frames(&self) -> &[ImageFrame] {
        &self.frames
    }

    /// Consumes the image and returns its decoded frames.
    #[must_use]
    pub fn into_frames(self) -> Vec<ImageFrame> {
        self.frames
    }

    /// Returns `true` if the image has more than one frame.
    #[must_use]
    pub fn is_animated(&self) -> bool {
        self.frames.len() > 1
    }

    /// Number of times the animation should loop, or `None` to loop forever.
    #[must_use]
    pub fn loops(&self) -> Option<NonZeroU32> {
        self.loops
    }
}

/// Decodes still and animated images using a dedicated `tgk-ladybird-host` process.
#[derive(Debug)]
pub struct ImageDecoder {
    session: Session,
    location: HostLocation,
}

impl ImageDecoder {
    /// Locates and starts a `tgk-ladybird-host` process for image decoding.
    ///
    /// # Errors
    ///
    /// Returns an error if no host can be found or if launching the host fails.
    pub fn new(options: &LadybirdOptions) -> Result<Self, LadybirdError> {
        let (session, location) = options.spawn()?;
        Ok(Self { session, location })
    }

    /// Location of the host executable backing this decoder.
    #[must_use]
    pub fn location(&self) -> &HostLocation {
        &self.location
    }

    /// Decodes an encoded image file from `bytes`.
    ///
    /// # Errors
    ///
    /// Returns an error if the image format is invalid or unsupported, the decoded image exceeds
    /// the size limit, the payload exceeds the wire protocol limit, or the host fails or times
    /// out.
    pub fn decode(&self, bytes: Vec<u8>) -> Result<DecodedImage, LadybirdError> {
        self.session.decode(bytes, DECODE_TIMEOUT)
    }
}
