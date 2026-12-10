//! External resources for the terminal model: shared memory, files, and optional decoders.

use std::collections::HashMap;
use std::fmt;

/// Error returned when a [`Media`] backend cannot load or decode image data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MediaError {
    /// The requested shared-memory object or file does not exist.
    Missing,
    /// The payload is not valid zlib or PNG data.
    Corrupt,
    /// This backend does not support the requested operation (default for zlib/PNG decoding).
    Unsupported,
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Missing => "object or file not found",
            Self::Corrupt => "corrupt image or compressed data",
            Self::Unsupported => "operation not supported by this media backend",
        })
    }
}

impl std::error::Error for MediaError {}

/// A decoded RGBA image returned by [`Media::decode_png`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// Row-major RGBA pixels with straight alpha (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
}

/// Resource provider for out-of-band terminal data (shared memory, files, zlib, and PNG).
///
/// Keeping these behind a trait lets tests run purely in memory via [`InMemory`] without OS I/O
/// or runtime dependencies in `tgk-protocol`. Tests that exercise compressed or PNG uploads can
/// override [`Media::inflate`] and [`Media::decode_png`].
pub trait Media {
    /// Reads and unlinks the shared-memory object `name`.
    ///
    /// Mirrors real terminals, which unlink an opened object even if decoding later fails.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::Missing`] if no object with `name` exists.
    fn take_shared_memory(&mut self, name: &[u8]) -> Result<Vec<u8>, MediaError>;

    /// Reads the file at `path` without deleting it.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::Missing`] if no file exists at `path`.
    fn read_file(&mut self, path: &[u8]) -> Result<Vec<u8>, MediaError>;

    /// Reads and deletes the temporary file at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::Missing`] if no file exists at `path`.
    fn take_file(&mut self, path: &[u8]) -> Result<Vec<u8>, MediaError>;

    /// Inflates zlib-compressed `data` (RFC 1950), rejecting outputs larger than `limit` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::Corrupt`] if decompression fails or exceeds `limit`, or
    /// [`MediaError::Unsupported`] (the default) if this backend does not provide zlib.
    fn inflate(&mut self, data: &[u8], limit: usize) -> Result<Vec<u8>, MediaError> {
        let _ = (data, limit);
        Err(MediaError::Unsupported)
    }

    /// Decodes a PNG file into raw RGBA pixels.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::Corrupt`] if `data` is not a valid PNG, or
    /// [`MediaError::Unsupported`] (the default) if this backend has no PNG decoder.
    fn decode_png(&mut self, data: &[u8]) -> Result<DecodedImage, MediaError> {
        let _ = data;
        Err(MediaError::Unsupported)
    }
}

/// In-memory [`Media`] store used by [`Model::new`](super::Model::new).
///
/// An empty store behaves like a remote terminal over SSH where no local files or shared-memory
/// objects are reachable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InMemory {
    objects: HashMap<Vec<u8>, Vec<u8>>,
    files: HashMap<Vec<u8>, Vec<u8>>,
}

impl InMemory {
    /// Creates an empty in-memory media store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts or replaces a shared-memory object under `name`.
    pub fn create_shared_memory(&mut self, name: impl Into<Vec<u8>>, data: Vec<u8>) {
        self.objects.insert(name.into(), data);
    }

    /// Inserts or replaces a file at `path`.
    pub fn create_file(&mut self, path: impl Into<Vec<u8>>, data: Vec<u8>) {
        self.files.insert(path.into(), data);
    }

    /// Returns `true` if a shared-memory object named `name` is present.
    #[must_use]
    pub fn has_shared_memory(&self, name: &[u8]) -> bool {
        self.objects.contains_key(name)
    }

    /// Returns `true` if a file exists at `path`.
    #[must_use]
    pub fn has_file(&self, path: &[u8]) -> bool {
        self.files.contains_key(path)
    }

    /// Returns the number of unconsumed shared-memory objects.
    #[must_use]
    pub fn shared_memory_count(&self) -> usize {
        self.objects.len()
    }

    /// Returns the number of files currently stored.
    #[must_use]
    pub fn file_count(&self) -> usize {
        self.files.len()
    }
}

impl Media for InMemory {
    fn take_shared_memory(&mut self, name: &[u8]) -> Result<Vec<u8>, MediaError> {
        self.objects.remove(name).ok_or(MediaError::Missing)
    }

    fn read_file(&mut self, path: &[u8]) -> Result<Vec<u8>, MediaError> {
        self.files.get(path).cloned().ok_or(MediaError::Missing)
    }

    fn take_file(&mut self, path: &[u8]) -> Result<Vec<u8>, MediaError> {
        self.files.remove(path).ok_or(MediaError::Missing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_memory_is_gone_once_opened() {
        let mut media = InMemory::new();
        media.create_shared_memory("/tgk1", vec![1, 2, 3]);
        assert!(media.has_shared_memory(b"/tgk1"));
        assert_eq!(media.shared_memory_count(), 1);
        assert_eq!(media.take_shared_memory(b"/tgk1"), Ok(vec![1, 2, 3]));
        assert!(!media.has_shared_memory(b"/tgk1"));
        assert_eq!(media.take_shared_memory(b"/tgk1"), Err(MediaError::Missing));
    }

    #[test]
    fn files_stay_until_taken() {
        let mut media = InMemory::new();
        media.create_file("/tmp/a", vec![7]);
        assert_eq!(media.read_file(b"/tmp/a"), Ok(vec![7]));
        assert_eq!(media.read_file(b"/tmp/a"), Ok(vec![7]));
        assert_eq!(media.take_file(b"/tmp/a"), Ok(vec![7]));
        assert!(!media.has_file(b"/tmp/a"));
        assert_eq!(media.read_file(b"/tmp/a"), Err(MediaError::Missing));
        assert_eq!(media.take_file(b"/tmp/a"), Err(MediaError::Missing));
    }

    #[test]
    fn decoders_are_unsupported_by_default() {
        let mut media = InMemory::new();
        assert_eq!(media.inflate(b"x", 10), Err(MediaError::Unsupported));
        assert_eq!(media.decode_png(b"x"), Err(MediaError::Unsupported));
    }
}
