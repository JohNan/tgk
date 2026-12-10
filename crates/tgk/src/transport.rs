//! Pixel transport staging (shared memory, temporary files, and inline base64/zlib).
//!
//! [`Stager`] prepares pixel payloads for individual Kitty graphics commands: it writes into a
//! fresh shared-memory object, a private temporary file, or an inline buffer (with optional
//! parallel zlib compression) and returns a [`Staged`] handle. Shared-memory and temp-file
//! objects use sequential names under a per-stager prefix so [`Stager::release`] can sweep up
//! any leftovers after a frame fails or is cancelled.

use std::collections::hash_map::RandomState;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions};
use std::hash::BuildHasher;
use std::io::{self, Write as _};
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Instant;

use miniz_oxide::deflate::core::{
    CompressorOxide, TDEFLFlush, TDEFLStatus, compress, create_comp_flags_from_zip_params,
};
use miniz_oxide::{MZ_ADLER32_INIT, mz_adler32_oxide};
use tgk_core::{PixelSize, parallel};
use tgk_protocol::kitty::{Medium, Pixels, TEMPORARY_FILE_MARKER};
use tgk_term::Graphics;

use crate::shm;

/// Medium used to transfer pixel data to the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Transport {
    /// Fresh POSIX shared-memory object per update (read and unlinked by the terminal).
    /// Fastest option; requires a local terminal on the same host.
    SharedMemory,
    /// Temporary file per update in a private directory (read and deleted by the terminal).
    /// Fallback for local terminals without shared-memory support.
    TempFile,
    /// Base64-encoded payload embedded in escape sequences (zlib-compressed when smaller).
    /// Works everywhere including over SSH, but has the lowest throughput.
    Inline,
}

impl Transport {
    /// Human-readable name (`"shared memory"`, `"temporary file"`, or `"inline"`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::SharedMemory => "shared memory",
            Self::TempFile => "temporary file",
            Self::Inline => "inline",
        }
    }

    /// Iterates over supported transports for `graphics`, fastest first (`Inline` is always included).
    pub fn working(graphics: &Graphics) -> impl Iterator<Item = Self> {
        [
            (Self::SharedMemory, graphics.shared_memory.works()),
            (Self::TempFile, graphics.temp_file.works()),
            (Self::Inline, true),
        ]
        .into_iter()
        .filter_map(|(transport, works)| works.then_some(transport))
    }

    /// Returns `true` if this transport supports tiled presentation.
    ///
    /// Inline mode cannot safely tile because multi-chunk reloads blank the image mid-stream and
    /// partial edits can flash before a synchronized update finishes in Kitty.
    #[must_use]
    pub fn can_tile(self) -> bool {
        self != Self::Inline
    }

    /// Stable machine-readable identifier for JSON reports (`"shm"`, `"file"`, or `"inline"`).
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::SharedMemory => "shm",
            Self::TempFile => "file",
            Self::Inline => "inline",
        }
    }
}

impl fmt::Display for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Error returned when staging pixel data for a [`Transport`] fails.
#[derive(Debug)]
pub struct TransportError {
    transport: Transport,
    action: &'static str,
    source: io::Error,
}

impl TransportError {
    fn new(transport: Transport, action: &'static str) -> impl FnOnce(io::Error) -> Self {
        move |source| Self {
            transport,
            action,
            source,
        }
    }

    /// Transport that encountered the failure.
    #[must_use]
    pub fn transport(&self) -> Transport {
        self.transport
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} transport: failed to {}: {}",
            self.transport, self.action, self.source
        )
    }
}

impl std::error::Error for TransportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Storage backend for staged pixel objects (OS shared memory/files in production, in-memory map
/// in tests).
pub(crate) trait Store: Send {
    fn create_shared_memory(
        &mut self,
        name: &str,
        len: usize,
        fill: &mut dyn FnMut(&mut [u8]),
    ) -> io::Result<()>;

    fn unlink_shared_memory(&mut self, name: &str);

    fn create_directory(&mut self, path: &Path) -> io::Result<()>;

    fn create_file(&mut self, path: &Path, data: &[u8]) -> io::Result<()>;

    fn remove_file(&mut self, path: &Path);

    fn remove_directory(&mut self, path: &Path);
}

#[derive(Debug, Default)]
pub(crate) struct SystemStore;

impl Store for SystemStore {
    fn create_shared_memory(
        &mut self,
        name: &str,
        len: usize,
        fill: &mut dyn FnMut(&mut [u8]),
    ) -> io::Result<()> {
        shm::create(name, len, fill)
    }

    fn unlink_shared_memory(&mut self, name: &str) {
        shm::unlink(name);
    }

    fn create_directory(&mut self, path: &Path) -> io::Result<()> {
        DirBuilder::new().mode(0o700).create(path)
    }

    fn create_file(&mut self, path: &Path, data: &[u8]) -> io::Result<()> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?
            .write_all(data)
    }

    fn remove_file(&mut self, path: &Path) {
        let _ = fs::remove_file(path);
    }

    fn remove_directory(&mut self, path: &Path) {
        let _ = fs::remove_dir(path);
    }
}

/// Maximum shm name length (macOS limits `shm_open` names to 31 bytes including leading `/`).
const NAME_LEN: usize = 30;

/// Stack-allocated POSIX shared-memory name (`/tgk<pid><random><seq>` in base 36).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ShmName {
    bytes: [u8; NAME_LEN],
    len: usize,
}

impl ShmName {
    pub(crate) fn prefix() -> Self {
        let random = RandomState::new().hash_one((std::process::id(), Instant::now()));
        let mut prefix = Self {
            bytes: [0; NAME_LEN],
            len: 4,
        };
        prefix.bytes[..4].copy_from_slice(b"/tgk");
        // PID (< 36^5) takes 5 digits, random part takes 8 digits, leaving 13 bytes for sequence.
        prefix.len = push_base36(&mut prefix.bytes, 4, u64::from(std::process::id()), 5)
            .and_then(|len| push_base36(&mut prefix.bytes, len, random % 36_u64.pow(8), 8))
            .expect("prefix fits within NAME_LEN");
        prefix
    }

    pub(crate) fn with_sequence(self, sequence: u64) -> Self {
        let mut name = self;
        name.len = push_base36(&mut name.bytes, name.len, sequence, 1).unwrap_or(name.len);
        name
    }

    pub(crate) fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..self.len]).unwrap_or_default()
    }
}

impl fmt::Debug for ShmName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn push_base36(out: &mut [u8], mut len: usize, mut value: u64, width: usize) -> Option<usize> {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut digits = [0; 13];
    let mut count = 0;
    while value > 0 || count < width.max(1) {
        digits[count] = DIGITS[(value % 36) as usize];
        value /= 36;
        count += 1;
    }
    for &digit in digits[..count].iter().rev() {
        *out.get_mut(len)? = digit;
        len += 1;
    }
    Some(len)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Staged<'a> {
    SharedMemory { name: ShmName, len: u32 },
    TempFile { path: &'a [u8], len: u32 },
    Inline { data: &'a [u8], compressed: bool },
}

impl Staged<'_> {
    pub(crate) fn medium(&self) -> Medium<'_> {
        match self {
            Self::SharedMemory { name, len } => Medium::SharedMemory {
                name: name.as_str(),
                size: *len,
            },
            Self::TempFile { path, len } => Medium::TempFile {
                path,
                size: Some(*len),
            },
            Self::Inline { data, .. } => Medium::Inline(data),
        }
    }

    pub(crate) fn pixels(&self, size: PixelSize, rgb: bool) -> Pixels<'_> {
        let medium = self.medium();
        let pixels = if rgb {
            Pixels::rgb(size.width, size.height, medium)
        } else {
            Pixels::rgba(size.width, size.height, medium)
        };
        if self.is_compressed() {
            pixels.compressed()
        } else {
            pixels
        }
    }

    pub(crate) fn is_compressed(&self) -> bool {
        matches!(
            self,
            Self::Inline {
                compressed: true,
                ..
            }
        )
    }

    pub(crate) fn data_len(&self) -> usize {
        match self {
            Self::SharedMemory { len, .. } | Self::TempFile { len, .. } => *len as usize,
            Self::Inline { data, .. } => data.len(),
        }
    }
}

/// Payloads smaller than 4 KiB fit in one inline chunk anyway, so skip zlib overhead.
const COMPRESS_MIN: usize = 4096;

/// Default fast zlib level for inline transport (~1.7 GB/s on web pages, ~240 MB/s on photos).
pub(crate) const FAST_COMPRESSION: u8 = 1;

/// Slightly stronger zlib level for slow links (~2.5× slower, ~25% smaller on web pages).
pub(crate) const SMALL_COMPRESSION: u8 = 2;

pub(crate) struct Stager {
    transport: Transport,
    store: Box<dyn Store>,
    prefix: ShmName,
    next: u64,
    directory: Option<PathBuf>,
    path: PathBuf,
    buffer: Vec<u8>,
    /// Grow-only buffer for compressed inline output (valid slice is `..compressed_len`).
    compressed: Vec<u8>,
    compressed_len: usize,
    compressor: Option<Box<CompressorOxide>>,
    parts: Vec<Part>,
    level: u8,
}

/// Minimum bytes per worker thread for parallel deflate (~256 KiB).
const PART_LEN: u64 = 256 << 10;

/// Per-thread raw deflate compressor for parallel zlib compression.
struct Part {
    compressor: Box<CompressorOxide>,
    written: usize,
    adler: u32,
    done: bool,
}

impl Part {
    fn new() -> Self {
        Self {
            // Raw deflate (window_bits = -15); parts are concatenated under one shared zlib header + Adler-32.
            compressor: Box::new(CompressorOxide::new(create_comp_flags_from_zip_params(
                i32::from(FAST_COMPRESSION),
                -15,
                0,
            ))),
            written: 0,
            adler: MZ_ADLER32_INIT,
            done: false,
        }
    }

    fn compress(&mut self, data: &[u8], out: &mut [u8], level: u8, last: bool) {
        self.compressor.reset();
        self.compressor.set_compression_level_raw(level);
        let flush = if last {
            TDEFLFlush::Finish
        } else {
            TDEFLFlush::Sync
        };
        let (status, consumed, written) = compress(&mut self.compressor, data, out, flush);
        self.done = consumed == data.len()
            && match flush {
                TDEFLFlush::Finish => status == TDEFLStatus::Done,
                // If output completely filled `out`, `miniz_oxide` may still have buffered flush bytes.
                _ => status == TDEFLStatus::Okay && written < out.len(),
            };
        self.written = written;
        self.adler = mz_adler32_oxide(MZ_ADLER32_INIT, data);
    }
}

/// Combines two consecutive Adler-32 checksums (equivalent to zlib's `adler32_combine`).
fn adler32_combine(first: u32, second: u32, len: usize) -> u32 {
    const BASE: u64 = 65_521;
    let remainder = (len as u64) % BASE;
    let mut low = u64::from(first & 0xffff);
    let mut high = (remainder * low) % BASE;
    low += u64::from(second & 0xffff) + BASE - 1;
    high += u64::from(first >> 16) + u64::from(second >> 16) + BASE - remainder;
    if low >= BASE {
        low -= BASE;
    }
    if low >= BASE {
        low -= BASE;
    }
    if high >= BASE << 1 {
        high -= BASE << 1;
    }
    if high >= BASE {
        high -= BASE;
    }
    u32::try_from(high << 16 | low).unwrap_or(0)
}

impl fmt::Debug for Stager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Stager")
            .field("transport", &self.transport)
            .field("prefix", &self.prefix)
            .field("next", &self.next)
            .field("directory", &self.directory)
            .finish_non_exhaustive()
    }
}

impl Stager {
    pub(crate) fn new(transport: Transport, store: Box<dyn Store>) -> Self {
        Self {
            transport,
            store,
            prefix: ShmName::prefix(),
            next: 0,
            directory: None,
            path: PathBuf::new(),
            buffer: Vec::new(),
            compressed: Vec::new(),
            compressed_len: 0,
            compressor: None,
            parts: Vec::new(),
            level: FAST_COMPRESSION,
        }
    }

    pub(crate) fn set_compression_level(&mut self, level: u8) {
        self.level = level;
    }

    pub(crate) fn transport(&self) -> Transport {
        self.transport
    }

    pub(crate) fn mark(&self) -> u64 {
        self.next
    }

    pub(crate) fn stage(
        &mut self,
        len: usize,
        compressible: bool,
        fill: impl FnOnce(&mut [u8]),
    ) -> Result<Staged<'_>, TransportError> {
        let size = || u32::try_from(len).map_err(|_| io::Error::from(io::ErrorKind::FileTooLarge));
        match self.transport {
            Transport::SharedMemory => {
                let len32 = size().map_err(TransportError::new(
                    Transport::SharedMemory,
                    "create shared-memory object",
                ))?;
                let name = self.name(self.next);
                self.next += 1;
                let mut fill = Some(fill);
                self.store
                    .create_shared_memory(name.as_str(), len, &mut |bytes| {
                        if let Some(fill) = fill.take() {
                            fill(bytes);
                        }
                    })
                    .map_err(TransportError::new(
                        Transport::SharedMemory,
                        "create shared-memory object",
                    ))?;
                Ok(Staged::SharedMemory { name, len: len32 })
            }
            Transport::TempFile => {
                let error = TransportError::new(Transport::TempFile, "write temporary file");
                let len32 = size().map_err(error)?;
                self.buffer.resize(len, 0);
                fill(&mut self.buffer);
                self.temp_file_path(self.next).map_err(TransportError::new(
                    Transport::TempFile,
                    "create private temporary directory",
                ))?;
                self.next += 1;
                self.store
                    .create_file(&self.path, &self.buffer)
                    .map_err(TransportError::new(
                        Transport::TempFile,
                        "write temporary file",
                    ))?;
                Ok(Staged::TempFile {
                    path: self.path.as_os_str().as_bytes(),
                    len: len32,
                })
            }
            Transport::Inline => {
                self.buffer.resize(len, 0);
                fill(&mut self.buffer);
                if compressible && len >= COMPRESS_MIN && self.compress() {
                    Ok(Staged::Inline {
                        data: &self.compressed[..self.compressed_len],
                        compressed: true,
                    })
                } else {
                    Ok(Staged::Inline {
                        data: &self.buffer,
                        compressed: false,
                    })
                }
            }
        }
    }

    /// Compresses `self.buffer` into `self.compressed` if smaller, using parallel deflate for
    /// large buffers.
    fn compress(&mut self) -> bool {
        let parts = parallel::share(self.buffer.len() as u64, PART_LEN);
        if parts > 1 {
            return self.compress_in_parts(parts);
        }
        let compressor = self.compressor.get_or_insert_with(|| {
            Box::new(CompressorOxide::new(create_comp_flags_from_zip_params(
                i32::from(FAST_COMPRESSION),
                15, // Standard zlib stream (header + Adler-32 trailer).
                0,
            )))
        });
        compressor.reset();
        compressor.set_compression_level_raw(self.level);
        // If compressed output does not beat the uncompressed length, send raw bytes instead.
        let room = self.buffer.len() - 1;
        if self.compressed.len() < room {
            self.compressed.resize(room, 0);
        }
        let (status, consumed, written) = compress(
            compressor,
            &self.buffer,
            &mut self.compressed[..room],
            TDEFLFlush::Finish,
        );
        if status == TDEFLStatus::Done && consumed == self.buffer.len() {
            self.compressed_len = written;
            true
        } else {
            false
        }
    }

    /// Compresses `self.buffer` in `count` independent raw-deflate slices on worker threads, then
    /// stitches them into a single valid zlib stream with a combined Adler-32 checksum.
    fn compress_in_parts(&mut self, count: usize) -> bool {
        let len = self.buffer.len().div_ceil(count);
        let count = self.buffer.len().div_ceil(len);
        while self.parts.len() < count {
            self.parts.push(Part::new());
        }
        // Reserve enough headroom per slice for incompressible data stored as raw deflate blocks.
        let room = len + len / 64 + 64;
        let end = 2 + count * room;
        if self.compressed.len() < end {
            self.compressed.resize(end, 0);
        }
        let level = self.level;
        let work = self.parts[..count]
            .iter_mut()
            .zip(self.buffer.chunks(len))
            .zip(self.compressed[2..end].chunks_mut(room))
            .enumerate();
        parallel::run_at_once(work, |(index, ((part, data), out))| {
            part.compress(data, out, level, index + 1 == count);
        });
        let parts = &self.parts[..count];
        let total = 2 + parts.iter().map(|part| part.written).sum::<usize>() + 4;
        if parts.iter().any(|part| !part.done) || total >= self.buffer.len() {
            return false;
        }
        // Standard 32 KiB window, fastest-level zlib header.
        self.compressed[..2].copy_from_slice(&[0x78, 0x01]);
        let mut at = 2;
        let mut adler = MZ_ADLER32_INIT;
        for (index, (part, data)) in parts.iter().zip(self.buffer.chunks(len)).enumerate() {
            let from = 2 + index * room;
            self.compressed.copy_within(from..from + part.written, at);
            at += part.written;
            adler = adler32_combine(adler, part.adler, data.len());
        }
        self.compressed[at..at + 4].copy_from_slice(&adler.to_be_bytes());
        self.compressed_len = total;
        true
    }

    pub(crate) fn release(&mut self, objects: Range<u64>) {
        for sequence in objects {
            match self.transport {
                Transport::SharedMemory => {
                    let name = self.name(sequence);
                    self.store.unlink_shared_memory(name.as_str());
                }
                Transport::TempFile => {
                    if self.temp_file_path(sequence).is_ok() {
                        self.store.remove_file(&self.path);
                    }
                }
                Transport::Inline => {}
            }
        }
    }

    pub(crate) fn finish(&mut self) {
        if let Some(directory) = self.directory.take() {
            self.store.remove_directory(&directory);
        }
    }

    pub(crate) fn name(&self, sequence: u64) -> ShmName {
        self.prefix.with_sequence(sequence)
    }

    fn temp_file_path(&mut self, sequence: u64) -> io::Result<()> {
        if self.directory.is_none() {
            // Kitty protocol requires temporary file paths to contain `tty-graphics-protocol`.
            let name = format!("tgk-{}-{TEMPORARY_FILE_MARKER}", &self.prefix.as_str()[4..]);
            let directory = std::env::temp_dir().join(name);
            self.store.create_directory(&directory)?;
            self.directory = Some(directory);
        }
        let mut file = [0; 13];
        let len = push_base36(&mut file, 0, sequence, 1).unwrap_or(0);
        self.path.clear();
        if let Some(directory) = &self.directory {
            self.path.push(directory);
        }
        self.path.push(OsStr::from_bytes(&file[..len]));
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod memory {
    //! A store in memory, whose objects tests hand to the reference model.

    use std::collections::HashMap;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use super::Store;

    /// What a [`MemoryStore`] holds, shared with the test.
    #[derive(Debug, Default)]
    pub(crate) struct Objects {
        /// Shared-memory objects created and not yet taken or unlinked.
        pub(crate) shared_memory: HashMap<String, Vec<u8>>,
        /// Files created and not yet taken or removed.
        pub(crate) files: HashMap<PathBuf, Vec<u8>>,
        pub(crate) directories: Vec<PathBuf>,
        /// Every unlink and removal asked for.
        pub(crate) removals: usize,
    }

    /// A [`Store`] in memory.
    #[derive(Debug, Clone, Default)]
    pub(crate) struct MemoryStore {
        pub(crate) objects: Arc<Mutex<Objects>>,
    }

    impl Store for MemoryStore {
        fn create_shared_memory(
            &mut self,
            name: &str,
            len: usize,
            fill: &mut dyn FnMut(&mut [u8]),
        ) -> io::Result<()> {
            let mut objects = self.objects.lock().unwrap();
            if objects.shared_memory.contains_key(name) {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            let mut data = vec![0; len];
            fill(&mut data);
            objects.shared_memory.insert(name.to_owned(), data);
            Ok(())
        }

        fn unlink_shared_memory(&mut self, name: &str) {
            let mut objects = self.objects.lock().unwrap();
            objects.removals += 1;
            objects.shared_memory.remove(name);
        }

        fn create_directory(&mut self, path: &Path) -> io::Result<()> {
            self.objects
                .lock()
                .unwrap()
                .directories
                .push(path.to_owned());
            Ok(())
        }

        fn create_file(&mut self, path: &Path, data: &[u8]) -> io::Result<()> {
            let mut objects = self.objects.lock().unwrap();
            if objects.files.contains_key(path) {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            objects.files.insert(path.to_owned(), data.to_vec());
            Ok(())
        }

        fn remove_file(&mut self, path: &Path) {
            let mut objects = self.objects.lock().unwrap();
            objects.removals += 1;
            objects.files.remove(path);
        }

        fn remove_directory(&mut self, path: &Path) {
            self.objects
                .lock()
                .unwrap()
                .directories
                .retain(|directory| directory != path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::memory::MemoryStore;
    use super::*;
    use crate::test_rng::Rng;

    fn new_stager(transport: Transport) -> (Stager, MemoryStore) {
        let store = MemoryStore::default();
        (Stager::new(transport, Box::new(store.clone())), store)
    }

    #[test]
    fn names_are_short_unique_and_sequential() {
        let (stager, _) = new_stager(Transport::SharedMemory);
        let first = stager.name(0);
        assert!(first.as_str().starts_with("/tgk"));
        assert_eq!(first.as_str().len(), 4 + 5 + 8 + 1);
        assert_eq!(stager.name(35).as_str().len(), first.as_str().len());
        assert_eq!(stager.name(36).as_str().len(), first.as_str().len() + 1);
        assert!(stager.name(u64::MAX / 2).as_str().len() <= NAME_LEN);
        let (other, _) = new_stager(Transport::SharedMemory);
        assert_ne!(first, other.name(0), "each stager has its own random part");
        assert!(
            first.as_str()[1..]
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric())
        );
    }

    #[test]
    fn shared_memory_is_filled_in_place_and_released() {
        let (mut stager, store) = new_stager(Transport::SharedMemory);
        let start = stager.mark();
        let prepared = stager
            .stage(4, true, |bytes| bytes.copy_from_slice(b"rgba"))
            .unwrap();
        let Staged::SharedMemory { name, len } = prepared else {
            panic!("{prepared:?}");
        };
        assert_eq!(len, 4);
        assert!(!prepared.is_compressed());
        assert_eq!(
            store.objects.lock().unwrap().shared_memory[name.as_str()],
            b"rgba"
        );
        assert_eq!(
            prepared.medium(),
            Medium::SharedMemory {
                name: name.as_str(),
                size: 4
            }
        );
        stager.release(start..stager.mark());
        assert!(store.objects.lock().unwrap().shared_memory.is_empty());
    }

    #[test]
    fn temporary_files_live_in_a_private_directory_named_for_the_protocol() {
        let (mut stager, store) = new_stager(Transport::TempFile);
        let start = stager.mark();
        let path = match stager
            .stage(3, true, |bytes| bytes.copy_from_slice(b"rgb"))
            .unwrap()
        {
            Staged::TempFile { path, len: 3 } => PathBuf::from(OsStr::from_bytes(path)),
            other => panic!("{other:?}"),
        };
        assert!(path.to_string_lossy().contains(TEMPORARY_FILE_MARKER));
        stager.stage(2, true, |bytes| bytes.fill(9)).unwrap();
        {
            let objects = store.objects.lock().unwrap();
            assert_eq!(objects.files[&path], b"rgb");
            assert_eq!(objects.files.len(), 2);
            assert_eq!(objects.directories, [path.parent().unwrap()]);
        }
        stager.release(start..stager.mark());
        stager.finish();
        let objects = store.objects.lock().unwrap();
        assert!(objects.files.is_empty() && objects.directories.is_empty());
    }

    #[test]
    fn large_inline_data_is_compressed_in_parts_into_one_stream() {
        let (mut stager, _store) = new_stager(Transport::Inline);
        // 6 MB of rows that repeat with variations: compressible, and different per part.
        let len = 6 << 20;
        let fill = |bytes: &mut [u8]| {
            for (index, byte) in bytes.iter_mut().enumerate() {
                *byte = u8::try_from((index / 3 + index / 4096) % 251).unwrap();
            }
        };
        let mut expected = vec![0; len];
        fill(&mut expected);
        for level in [1, 2] {
            stager.set_compression_level(level);
            let prepared = stager.stage(len, true, fill).unwrap();
            assert!(prepared.is_compressed());
            let Staged::Inline { data, .. } = prepared else {
                panic!("{prepared:?}");
            };
            assert!(data.len() < len / 4, "{} bytes", data.len());
            let inflated = miniz_oxide::inflate::decompress_to_vec_zlib(data).unwrap();
            assert!(inflated == expected, "level {level}");
        }
        // Noise does not shrink, in parts either.
        let mut rng = Rng::new(7);
        let noise = stager.stage(len, true, |bytes| rng.fill(bytes)).unwrap();
        assert!(!noise.is_compressed());
    }

    #[test]
    fn a_part_that_does_not_compress_leaves_the_stream_whole() {
        let (mut stager, _store) = new_stager(Transport::Inline);
        // 6 MB, the first eighth noise and the rest one color: the noise grows as it is
        // compressed, the rest shrinks to almost nothing.
        let len = 6 << 20;
        let mut expected = vec![0x40; len];
        Rng::new(11).fill(&mut expected[..len / 8]);
        for level in [1, 2] {
            stager.set_compression_level(level);
            let prepared = stager
                .stage(len, true, |bytes| bytes.copy_from_slice(&expected))
                .unwrap();
            assert!(prepared.is_compressed(), "level {level}");
            let Staged::Inline { data, .. } = prepared else {
                panic!("{prepared:?}");
            };
            let inflated = miniz_oxide::inflate::decompress_to_vec_zlib(data)
                .unwrap_or_else(|error| panic!("level {level}: {:?}", error.status));
            assert!(inflated == expected, "level {level}");
        }
    }

    #[test]
    fn checksums_combine_as_one_over_the_whole() {
        let data: Vec<u8> = (0..300_000_u32)
            .map(|n| u8::try_from(n % 253).unwrap())
            .collect();
        let whole = mz_adler32_oxide(MZ_ADLER32_INIT, &data);
        for split in [0, 1, 65_520, 65_521, 100_000, 299_999, 300_000] {
            let (first, second) = data.split_at(split);
            let combined = adler32_combine(
                mz_adler32_oxide(MZ_ADLER32_INIT, first),
                mz_adler32_oxide(MZ_ADLER32_INIT, second),
                second.len(),
            );
            assert_eq!(combined, whole, "split at {split}");
        }
    }

    #[test]
    fn inline_data_is_compressed_when_that_shrinks_it() {
        let (mut stager, store) = new_stager(Transport::Inline);
        let prepared = stager.stage(100_000, true, |bytes| bytes.fill(7)).unwrap();
        assert!(prepared.is_compressed());
        let Staged::Inline { data, .. } = prepared else {
            panic!("{prepared:?}");
        };
        assert!(data.len() < 1000, "{} bytes", data.len());
        let inflated = miniz_oxide::inflate::decompress_to_vec_zlib(data).unwrap();
        assert_eq!(inflated, vec![7; 100_000]);
        // Noise does not shrink; small data is not worth it; nor is data marked so.
        let mut rng = Rng::new(7);
        let noise = stager.stage(10_000, true, |bytes| rng.fill(bytes)).unwrap();
        assert!(!noise.is_compressed());
        assert_eq!(noise.data_len(), 10_000);
        assert!(
            !stager
                .stage(100, true, |bytes| bytes.fill(0))
                .unwrap()
                .is_compressed()
        );
        assert!(
            !stager
                .stage(9000, false, |bytes| bytes.fill(0))
                .unwrap()
                .is_compressed()
        );
        assert_eq!(stager.mark(), 0, "inline data has no objects");
        assert_eq!(store.objects.lock().unwrap().removals, 0);
    }

    #[test]
    fn failures_name_the_transport_and_the_action() {
        let (mut stager, _) = new_stager(Transport::SharedMemory);
        let name = stager.name(0);
        let prepared = stager.stage(1, true, |_| {}).unwrap();
        assert!(
            matches!(prepared, Staged::SharedMemory { name: prepared, .. } if prepared == name)
        );
        // The same name again, as if the sequence had wrapped.
        stager.next = 0;
        let error = stager.stage(1, true, |_| {}).unwrap_err();
        assert_eq!(error.transport(), Transport::SharedMemory);
        assert!(
            error
                .to_string()
                .starts_with("shared memory transport: failed to create shared-memory object: "),
            "{error}"
        );
    }

    #[test]
    fn the_system_store_creates_private_files() {
        use std::os::unix::fs::PermissionsExt;

        let mut store = SystemStore;
        let directory = std::env::temp_dir().join(format!(
            "tgk-store-test-{}-{TEMPORARY_FILE_MARKER}",
            std::process::id()
        ));
        store.create_directory(&directory).unwrap();
        let file = directory.join("1");
        store.create_file(&file, b"pixels").unwrap();
        assert!(
            store.create_file(&file, b"again").is_err(),
            "never overwrites"
        );
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&directory), mode(&file)), (0o700, 0o600));
        assert_eq!(fs::read(&file).unwrap(), b"pixels");
        store.remove_file(&file);
        store.remove_file(&file);
        store.remove_directory(&directory);
        assert!(!directory.exists());
    }
}
