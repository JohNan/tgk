//! POSIX shared-memory creation and `mmap` wrapper (the only `unsafe` module in `tgk`).
//!
//! macOS does not support `write(2)` on POSIX shared-memory descriptors, so frames are written
//! through a temporary `mmap` mapping that is unmapped before the object name is handed to the
//! terminal.

#![allow(
    unsafe_code,
    reason = "POSIX shared memory requires mmap/munmap; invariants are documented per block"
)]

use std::io;
use std::os::fd::OwnedFd;
use std::ptr::NonNull;

use rustix::fs::Mode;
use rustix::mm::{self, MapFlags, ProtFlags};
use rustix::shm;

/// Creates a user-only (`0600`) shared-memory object of `len` bytes at `name` and fills it
/// through a temporary mapping. Unlinks the object on error or panic; otherwise leaves it for
/// the terminal to unlink after reading.
///
/// `name` must be unguessable and unpublished until this function returns (see [`Mapping::bytes_mut`]).
pub(crate) fn create(name: &str, len: usize, fill: &mut dyn FnMut(&mut [u8])) -> io::Result<()> {
    check_len(len)?;
    let fd = shm::open(
        name,
        shm::OFlags::CREATE | shm::OFlags::EXCL | shm::OFlags::RDWR,
        Mode::RUSR | Mode::WUSR,
    )?;
    let mut created = Created { name, keep: false };
    size_and_fill(&fd, len, fill)?;
    created.keep = true;
    Ok(())
}

/// RAII guard that unlinks a freshly created shm object on error or unwind unless disarmed.
struct Created<'a> {
    name: &'a str,
    keep: bool,
}

impl Drop for Created<'_> {
    fn drop(&mut self) {
        if !self.keep {
            let _ = shm::unlink(self.name);
        }
    }
}

fn check_len(len: usize) -> io::Result<()> {
    if len == 0 || isize::try_from(len).is_err() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    Ok(())
}

/// Unlinks `name` if it still exists (ignoring `ENOENT`, since the terminal normally unlinks it).
pub(crate) fn unlink(name: &str) {
    let _ = shm::unlink(name);
}

fn size_and_fill(fd: &OwnedFd, len: usize, fill: &mut dyn FnMut(&mut [u8])) -> io::Result<()> {
    // On macOS, a POSIX shm object can only be ftruncated once; new objects are zero-filled.
    rustix::fs::ftruncate(fd, len as u64)?;
    let mut mapping = Mapping::new(fd, len)?;
    fill(mapping.bytes_mut());
    Ok(())
}

struct Mapping {
    start: NonNull<u8>,
    len: usize,
}

impl Mapping {
    fn new(fd: &OwnedFd, len: usize) -> io::Result<Self> {
        check_len(len)?;
        let protection = ProtFlags::READ | ProtFlags::WRITE;
        // SAFETY: Passing a null address lets the OS choose an unused virtual region, so no
        // existing memory is overwritten. `len` is validated to be in `1..=isize::MAX` and `fd`
        // was just sized to `len` bytes via `ftruncate`, so all mapped pages are backed.
        let start = unsafe {
            mm::mmap(
                std::ptr::null_mut(),
                len,
                protection,
                MapFlags::SHARED,
                fd,
                0,
            )
        }?;
        let start = NonNull::new(start.cast::<u8>())
            .ok_or_else(|| io::Error::other("mmap returned a null mapping"))?;
        Ok(Self { start, len })
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: `start` points to a readable, writable, zero-initialized mapping of `len`
        // bytes (`len <= isize::MAX`) that stays mapped until `self` drops; the `&mut self`
        // borrow ties the slice lifetime to `self`. Exclusive access holds because no other
        // alias exists in this process and `create` opened the object with `O_EXCL` under a
        // fresh unguessable name that is not sent to the terminal until after unmapping. (A
        // same-UID process could inspect `/dev/shm` on Linux, but any same-UID process already
        // shares the trust boundary and can access this process's memory directly.)
        unsafe { std::slice::from_raw_parts_mut(self.start.as_ptr(), self.len) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: `(start, len)` was returned by `mmap` in `Mapping::new`, is unmapped only
        // once here, and no slice borrows outlive `self`.
        let _ = unsafe { mm::munmap(self.start.as_ptr().cast(), self.len) };
    }
}

#[cfg(test)]
mod tests {
    use std::collections::hash_map::RandomState;
    use std::hash::BuildHasher;

    use super::*;

    /// A name unique to this test run.
    fn name(tag: &str) -> String {
        let random = RandomState::new().hash_one(tag) % 1_000_000_000;
        format!("/tgkt{}{tag}{random}", std::process::id() % 100_000)
    }

    /// The contents of the object `name`, read through a mapping of its own.
    fn read_back(name: &str, len: usize) -> Vec<u8> {
        let fd = shm::open(name, shm::OFlags::RDWR, Mode::empty()).unwrap();
        let mut mapping = Mapping::new(&fd, len).unwrap();
        mapping.bytes_mut().to_vec()
    }

    #[test]
    fn objects_are_created_filled_and_left_for_the_terminal() {
        let name = name("a");
        let mut calls = 0;
        create(&name, 5000, &mut |bytes| {
            calls += 1;
            assert_eq!(bytes.len(), 5000);
            assert!(
                bytes.iter().all(|&byte| byte == 0),
                "new objects are zeroed"
            );
            bytes[4999] = 7;
            bytes[0] = 1;
        })
        .unwrap();
        assert_eq!(calls, 1);
        let contents = read_back(&name, 5000);
        assert_eq!((contents[0], contents[4999]), (1, 7));
        unlink(&name);
        assert!(shm::open(name.as_str(), shm::OFlags::RDONLY, Mode::empty()).is_err());
        // Unlinking what is gone is fine.
        unlink(&name);
    }

    #[test]
    fn a_panic_while_filling_leaves_no_object() {
        let name = name("c");
        let filling = std::panic::catch_unwind(|| {
            let _ = create(&name, 16, &mut |_| panic!("the fill failed"));
        });
        assert!(filling.is_err());
        assert!(shm::open(name.as_str(), shm::OFlags::RDONLY, Mode::empty()).is_err());
    }

    #[test]
    fn existing_names_and_empty_objects_are_refused() {
        let name = name("b");
        create(&name, 16, &mut |_| {}).unwrap();
        let error = create(&name, 16, &mut |_| panic!("filled an existing object")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        // The failed attempt left the first object alone.
        assert_eq!(read_back(&name, 16), [0; 16]);
        unlink(&name);
        let error = create(&name, 0, &mut |_| panic!("filled an empty object")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(shm::open(name.as_str(), shm::OFlags::RDONLY, Mode::empty()).is_err());
    }
}
