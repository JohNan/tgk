//! Publishing frames in POSIX shared memory for another terminal-owning process.
//!
//! When a background renderer (such as `tg serve`) renders on behalf of another application
//! that owns the terminal, it does not emit Kitty graphics commands directly. Instead, it
//! writes each frame into a fresh POSIX shared-memory object with an unguessable name from
//! [`SharedNames`] and passes that name to the host process; the terminal then opens, reads,
//! and unlinks the object. If a frame is rejected or never handed off, clean it up with
//! [`unlink`].
//!
//! ```no_run
//! let mut names = tgk::shared::SharedNames::new();
//! let name = names.next_name();
//! // Publish a 64×32 white RGBA frame.
//! tgk::shared::publish(&name, 4 * 64 * 32, |bytes| bytes.fill(0xff))?;
//! // Hand `name` to the terminal-owning app; if rejected, clean up:
//! tgk::shared::unlink(&name);
//! # Ok::<(), std::io::Error>(())
//! ```

use std::io;

use crate::shm;
use crate::transport::ShmName;

/// Generator for unique, unguessable POSIX shared-memory object names.
///
/// Format: `/tgk<pid><random><seq>` in base 36, capped at 30 bytes to stay within macOS's
/// `shm_open` name-length limit.
#[derive(Debug, Clone)]
pub struct SharedNames {
    prefix: ShmName,
    next: u64,
}

impl SharedNames {
    /// Creates a generator with a fresh randomized prefix unique to this instance.
    #[must_use]
    pub fn new() -> Self {
        Self {
            prefix: ShmName::prefix(),
            next: 0,
        }
    }

    /// Generates the next unique shared-memory object name.
    pub fn next_name(&mut self) -> String {
        let name = self.prefix.with_sequence(self.next);
        self.next += 1;
        name.as_str().to_owned()
    }
}

impl Default for SharedNames {
    fn default() -> Self {
        Self::new()
    }
}

/// Creates a user-private (`0600`) POSIX shared-memory object of `len` bytes at `name` and
/// populates it via `fill`.
///
/// On success, the object remains alive for the terminal to open and unlink. If creation,
/// mapping, or `fill` fails or panics, the object is unlinked immediately.
///
/// `name` must be fresh and not yet shared with any other process (use [`SharedNames`]), so
/// nothing can open the object concurrently while `fill` writes to it.
///
/// # Errors
///
/// Returns an [`io::Error`] if `len == 0`, the name already exists or is invalid, or sizing /
/// mapping the object fails.
pub fn publish(name: &str, len: usize, fill: impl FnOnce(&mut [u8])) -> io::Result<()> {
    let mut fill = Some(fill);
    shm::create(name, len, &mut |bytes| {
        if let Some(fill) = fill.take() {
            fill(bytes);
        }
    })
}

/// Unlinks the shared-memory object `name` if it still exists.
///
/// Missing objects are silently ignored because the terminal normally unlinks objects after
/// reading them.
pub fn unlink(name: &str) {
    shm::unlink(name);
}

#[cfg(test)]
mod tests {
    use rustix::fs::Mode;
    use rustix::shm::{self, OFlags};

    use super::*;

    #[test]
    fn names_are_short_and_never_repeat() {
        let mut names = SharedNames::new();
        let first = names.next_name();
        let second = names.next_name();
        assert!(first.starts_with("/tgk"), "{first}");
        assert_ne!(first, second);
        assert!(first.len() <= 30 && second.len() <= 30);
        assert_ne!(
            SharedNames::new().next_name(),
            first,
            "each has a prefix of its own"
        );
    }

    #[test]
    fn a_published_object_holds_its_bytes_until_it_is_unlinked() {
        let mut names = SharedNames::new();
        let name = names.next_name();
        publish(&name, 4096, |bytes| bytes.fill(7)).expect("the object is published");
        let fd = shm::open(name.as_str(), OFlags::RDONLY, Mode::empty()).expect("it is there");
        let size = rustix::fs::fstat(&fd).expect("it has a size").st_size;
        assert!(size >= 4096, "{size}");
        drop(fd);
        unlink(&name);
        assert!(shm::open(name.as_str(), OFlags::RDONLY, Mode::empty()).is_err());
        // Unlinking what is gone does nothing.
        unlink(&name);
    }

    #[test]
    fn nothing_is_left_when_publishing_fails() {
        let mut names = SharedNames::new();
        let name = names.next_name();
        assert!(
            publish(&name, 0, |_| {}).is_err(),
            "an empty object is no picture"
        );
        assert!(shm::open(name.as_str(), OFlags::RDONLY, Mode::empty()).is_err());
    }
}
