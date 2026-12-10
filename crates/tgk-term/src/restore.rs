//! Emergency terminal restoration for panic hooks and repeated termination signals.
//!
//! While a terminal is open, this module caches a duplicated tty descriptor, original termios
//! attributes, and pre-built mode-undo bytes so restoration can run without allocating, blocking
//! indefinitely on locks, or waiting long on the writer thread.

use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex, MutexGuard, Once, TryLockError};
use std::time::Duration;

use rustix::io::Errno;
use rustix::termios::{self, OptionalActions, Termios};
use tgk_protocol::sequence;

use crate::mode::{Mode, write_undo};
use crate::writer::WriterControl;

/// Maximum time emergency restore waits for an in-flight writer syscall.
const WRITER_GRACE: Duration = Duration::from_millis(100);

static EMERGENCY: Mutex<Option<Emergency>> = Mutex::new(None);

static HOOK: Once = Once::new();

#[derive(Debug)]
struct Emergency {
    fd: OwnedFd,
    original: Termios,
    /// Pre-rendered prefix + reverse mode-undo bytes (capacity reserved up front).
    undo: Vec<u8>,
    writer: Option<Arc<WriterControl>>,
    restored: bool,
}

/// Arms emergency restore for the active session and installs a chained panic hook once.
pub(crate) fn arm(fd: OwnedFd, original: Termios) {
    let mut undo = Vec::with_capacity(512);
    write_prefix(&mut undo);
    let emergency = Emergency {
        fd,
        original,
        undo,
        writer: None,
        restored: false,
    };
    *lock() = Some(emergency);
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore();
            previous(info);
        }));
    });
}

pub(crate) fn set_writer(writer: Arc<WriterControl>) {
    if let Some(emergency) = lock().as_mut() {
        emergency.writer = Some(writer);
    }
}

pub(crate) fn set_modes(modes: &[Mode]) {
    if let Some(emergency) = lock().as_mut() {
        emergency.undo.clear();
        write_prefix(&mut emergency.undo);
        write_undo(modes, &mut emergency.undo);
    }
}

pub(crate) fn restored() -> bool {
    lock().as_ref().is_some_and(|emergency| emergency.restored)
}

pub(crate) fn disarm() {
    *lock() = None;
}

/// Performs one-shot emergency restoration: abandons the writer, writes undo sequences, and
/// restores termios settings.
pub(crate) fn restore() {
    let Some(mut guard) = try_lock() else {
        return;
    };
    let Some(emergency) = guard.as_mut() else {
        return;
    };
    if emergency.restored {
        return;
    }
    emergency.restored = true;
    if let Some(writer) = &emergency.writer {
        writer.abandon(WRITER_GRACE);
    }
    write_all(&emergency.fd, &emergency.undo);
    let _ = termios::tcsetattr(&emergency.fd, OptionalActions::Now, &emergency.original);
}

/// Emits `CAN` + `ST` to abort any partial escape/string sequence, then ends synchronized output.
fn write_prefix(out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x18\x1b\\");
    sequence::end_synchronized_update(out);
}

fn write_all(fd: &OwnedFd, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        match rustix::io::write(fd, bytes) {
            Ok(0) => return,
            Ok(written) => bytes = &bytes[written..],
            Err(Errno::INTR | Errno::AGAIN) => {}
            Err(_) => return,
        }
    }
}

fn lock() -> MutexGuard<'static, Option<Emergency>> {
    EMERGENCY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Bounded `try_lock` (up to ~10 ms) so a panic on a thread already holding the lock won't deadlock.
fn try_lock() -> Option<MutexGuard<'static, Option<Emergency>>> {
    for _ in 0..100 {
        match EMERGENCY.try_lock() {
            Ok(guard) => return Some(guard),
            Err(TryLockError::Poisoned(poisoned)) => return Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_micros(100)),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use rustix::fs::{Mode as FileMode, OFlags};
    use rustix::termios::LocalModes;

    use super::*;
    use crate::tty::raw_attributes;

    /// Restoration writes the prefix and the undo sequences once, restores the settings and
    /// records that it ran.
    #[test]
    fn restores_once_with_the_undo_sequences() {
        let master =
            rustix::pty::openpt(rustix::pty::OpenptFlags::RDWR | rustix::pty::OpenptFlags::NOCTTY)
                .unwrap();
        rustix::pty::grantpt(&master).unwrap();
        rustix::pty::unlockpt(&master).unwrap();
        let name = rustix::pty::ptsname(&master, Vec::new()).unwrap();
        let slave = rustix::fs::open(
            name.as_c_str(),
            OFlags::RDWR | OFlags::NOCTTY,
            FileMode::empty(),
        )
        .unwrap();
        let original = termios::tcgetattr(&slave).unwrap();
        assert!(original.local_modes.contains(LocalModes::ICANON));
        termios::tcsetattr(&slave, OptionalActions::Now, &raw_attributes(&original)).unwrap();

        arm(
            rustix::io::fcntl_dupfd_cloexec(&slave, 0).unwrap(),
            original,
        );
        set_modes(&[Mode::HiddenCursor, Mode::AlternateScreen]);
        assert!(!restored());
        restore();
        restore();
        assert!(restored());
        disarm();

        assert!(
            termios::tcgetattr(&slave)
                .unwrap()
                .local_modes
                .contains(LocalModes::ICANON)
        );
        // Read while the slave is open: macOS discards unread output when it closes.
        let expected = b"\x18\x1b\\\x1b[?2026l\x1b[?1049l\x1b[?25h";
        let mut written = Vec::new();
        let mut master = std::fs::File::from(master);
        let mut buf = [0; 256];
        let mut fds = [rustix::event::PollFd::new(
            &master,
            rustix::event::PollFlags::IN,
        )];
        let timeout = crate::tty::timespec(std::time::Duration::from_secs(5));
        while written.len() < expected.len()
            && rustix::event::poll(&mut fds, Some(&timeout)).unwrap() > 0
        {
            let count = master.read(&mut buf).unwrap();
            written.extend_from_slice(&buf[..count]);
            fds = [rustix::event::PollFd::new(
                &master,
                rustix::event::PollFlags::IN,
            )];
        }
        drop(slave);
        assert_eq!(written, expected);
    }
}
