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

use tgk_core::{PixelSize, parallel};
use tgk_protocol::kitty::{Medium, Pixels, TEMPORARY_FILE_MARKER};
use tgk_term::Graphics;

use crate::deflate::{self, Part};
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

    /// Wraps the staged buffer as straight-alpha RGBA pixels of `size`.
    pub(crate) fn pixels(&self, size: PixelSize) -> Pixels<'_> {
        let pixels = Pixels::rgba(size.width, size.height, self.medium());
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

/// Zlib level for raw inline data (~700 MB/s on web pages, ~100 MB/s on photos).
const COMPRESSION: u8 = 2;

pub(crate) struct Stager {
    transport: Transport,
    store: Box<dyn Store>,
    prefix: ShmName,
    next: u64,
    directory: Option<PathBuf>,
    path: PathBuf,
    buffer: Vec<u8>,
    compressed: Vec<u8>,
    parts: Vec<Part>,
}

/// Minimum bytes per worker thread for parallel deflate (~256 KiB).
const PART_LEN: u64 = 256 << 10;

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
            parts: Vec::new(),
        }
    }

    pub(crate) fn mark(&self) -> u64 {
        self.next
    }

    /// Stages `len` bytes written by `fill` for transfer to the terminal.
    pub(crate) fn stage(
        &mut self,
        len: usize,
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
                let (data, compressed) = self.stage_inline(len, fill);
                Ok(Staged::Inline { data, compressed })
            }
        }
    }

    /// Writes `len` bytes via `fill` for inline transfer, returning the payload and whether it was
    /// compressed.
    pub(crate) fn stage_inline(
        &mut self,
        len: usize,
        fill: impl FnOnce(&mut [u8]),
    ) -> (&[u8], bool) {
        self.buffer.resize(len, 0);
        fill(&mut self.buffer);
        if len >= COMPRESS_MIN && self.compress() {
            (&self.compressed, true)
        } else {
            (&self.buffer, false)
        }
    }

    /// Compresses `self.buffer` into `self.compressed` (in parallel when large), returning `true`
    /// if the compressed output is smaller.
    fn compress(&mut self) -> bool {
        let count = parallel::share(self.buffer.len() as u64, PART_LEN);
        while self.parts.len() < count {
            self.parts.push(Part::new());
        }
        let parts = &mut self.parts[..count];
        let ranges = parallel::split(self.buffer.len(), count);
        let work = ranges.zip(parts.iter_mut()).enumerate();
        parallel::run_at_once(work, |(index, (range, part))| {
            part.compress(&self.buffer[range], COMPRESSION, index + 1 == count);
        });
        self.compressed.clear();
        deflate::join(parts.iter(), &mut self.compressed);
        self.compressed.len() < self.buffer.len()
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
            .stage(4, |bytes| bytes.copy_from_slice(b"rgba"))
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
            .stage(3, |bytes| bytes.copy_from_slice(b"rgb"))
            .unwrap()
        {
            Staged::TempFile { path, len: 3 } => PathBuf::from(OsStr::from_bytes(path)),
            other => panic!("{other:?}"),
        };
        assert!(path.to_string_lossy().contains(TEMPORARY_FILE_MARKER));
        stager.stage(2, |bytes| bytes.fill(9)).unwrap();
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
        let prepared = stager.stage(len, fill).unwrap();
        assert!(prepared.is_compressed());
        let Staged::Inline { data, .. } = prepared else {
            panic!("{prepared:?}");
        };
        assert!(data.len() < len / 4, "{} bytes", data.len());
        let inflated = miniz_oxide::inflate::decompress_to_vec_zlib(data).unwrap();
        assert!(inflated == expected);
        // Noise does not shrink, in parts either.
        let mut rng = Rng::new(7);
        let noise = stager.stage(len, |bytes| rng.fill(bytes)).unwrap();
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
        let (data, compressed) = stager.stage_inline(len, |bytes| bytes.copy_from_slice(&expected));
        assert!(compressed);
        let inflated = miniz_oxide::inflate::decompress_to_vec_zlib(data)
            .unwrap_or_else(|error| panic!("{:?}", error.status));
        assert!(inflated == expected);
    }

    #[test]
    fn inline_data_is_compressed_when_that_shrinks_it() {
        let (mut stager, store) = new_stager(Transport::Inline);
        let prepared = stager.stage(100_000, |bytes| bytes.fill(7)).unwrap();
        assert!(prepared.is_compressed());
        let Staged::Inline { data, .. } = prepared else {
            panic!("{prepared:?}");
        };
        assert!(data.len() < 1000, "{} bytes", data.len());
        let inflated = miniz_oxide::inflate::decompress_to_vec_zlib(data).unwrap();
        assert_eq!(inflated, vec![7; 100_000]);
        // Noise does not compress, and small payloads skip compression.
        let mut rng = Rng::new(7);
        let noise = stager.stage(10_000, |bytes| rng.fill(bytes)).unwrap();
        assert!(!noise.is_compressed());
        assert_eq!(noise.data_len(), 10_000);
        let small = stager.stage(100, |bytes| bytes.fill(0)).unwrap();
        assert!(!small.is_compressed());
        assert_eq!(stager.mark(), 0, "inline data has no objects");
        assert_eq!(store.objects.lock().unwrap().removals, 0);
    }

    #[test]
    fn failures_name_the_transport_and_the_action() {
        let (mut stager, _) = new_stager(Transport::SharedMemory);
        let name = stager.name(0);
        let prepared = stager.stage(1, |_| {}).unwrap();
        assert!(
            matches!(prepared, Staged::SharedMemory { name: prepared, .. } if prepared == name)
        );
        // The same name again, as if the sequence had wrapped.
        stager.next = 0;
        let error = stager.stage(1, |_| {}).unwrap_err();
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
