//! Low-level tty discovery, raw mode, window size queries, and timed reads.

use std::fmt;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Mode, OFlags};
use rustix::termios::{self, OptionalActions, SpecialCodeIndex, Termios};
use tgk_core::{CellSize, GridSize, PixelSize};

/// How [`Terminal::open`](crate::Terminal::open) located the terminal device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TtySource {
    /// Re-opened the controlling terminal identified via `stdin`, `stdout`, or `stderr`.
    StandardStream,
    /// Opened `/dev/tty` directly because no standard stream was the controlling terminal.
    DevTty,
    /// Re-opened `stdin`/`stdout` when both are a tty but the process has no controlling terminal.
    Unattached,
}

/// Owned handle to the terminal device, opened with its own file description so file flags do not
/// affect redirected standard streams.
#[derive(Debug)]
pub(crate) struct Tty {
    fd: OwnedFd,
    source: TtySource,
    stdout_is_terminal: bool,
    pollable: bool,
}

/// Error returned when opening the terminal device fails.
#[derive(Debug)]
#[non_exhaustive]
pub enum TtyError {
    /// Process has no controlling terminal and stdin/stdout are not both terminals.
    NotATerminal,
    /// An OS call failed while opening or duplicating the tty.
    Io {
        /// Short description of the failed operation.
        action: &'static str,
        /// Underlying I/O error.
        source: io::Error,
    },
}

impl fmt::Display for TtyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotATerminal => f.write_str(
                "no interactive terminal found (no controlling tty, and stdin/stdout are not a \
                 terminal)",
            ),
            Self::Io { action, source } => write!(f, "failed to {action}: {source}"),
        }
    }
}

impl std::error::Error for TtyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotATerminal => None,
            Self::Io { source, .. } => Some(source),
        }
    }
}

impl Tty {
    pub(crate) fn open() -> Result<Self, TtyError> {
        let streams = [
            rustix::stdio::stdin(),
            rustix::stdio::stdout(),
            rustix::stdio::stderr(),
        ];
        let session = rustix::process::getsid(None).ok();
        let controlling = streams
            .iter()
            .find(|&&stream| session.is_some() && termios::tcgetsid(stream).ok() == session);
        let (fd, source) = if let Some(&stream) = controlling {
            (reopen(stream)?, TtySource::StandardStream)
        } else {
            let flags = OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC;
            match rustix::fs::open("/dev/tty", flags, Mode::empty()) {
                Ok(fd) => (fd, TtySource::DevTty),
                // Fallback when running under a pty without a controlling terminal (e.g., tests).
                Err(_) if termios::isatty(streams[0]) && termios::isatty(streams[1]) => {
                    (reopen(streams[0])?, TtySource::Unattached)
                }
                Err(_) => return Err(TtyError::NotATerminal),
            }
        };
        let stdout_is_terminal = termios::isatty(streams[1]) && same_device(streams[1], &fd);
        let pollable = is_pollable(&fd);
        Ok(Self {
            fd,
            source,
            stdout_is_terminal,
            pollable,
        })
    }

    #[cfg(test)]
    pub(crate) fn from_fd(fd: OwnedFd) -> Self {
        let pollable = is_pollable(&fd);
        Self {
            fd,
            source: TtySource::DevTty,
            stdout_is_terminal: false,
            pollable,
        }
    }

    #[must_use]
    pub(crate) fn source(&self) -> TtySource {
        self.source
    }

    #[must_use]
    pub(crate) fn stdout_is_terminal(&self) -> bool {
        self.stdout_is_terminal
    }

    /// Returns `true` if `poll` works on this fd (macOS returns `POLLNVAL` for `/dev/tty`, so
    /// timed reads fall back to termios `VTIME` there).
    #[must_use]
    pub(crate) fn is_pollable(&self) -> bool {
        self.pollable
    }

    pub(crate) fn duplicate(&self) -> io::Result<OwnedFd> {
        Ok(rustix::io::fcntl_dupfd_cloexec(&self.fd, 0)?)
    }

    pub(crate) fn attributes(&self) -> io::Result<Termios> {
        Ok(termios::tcgetattr(&self.fd)?)
    }

    pub(crate) fn set_attributes(&self, attributes: &Termios) -> io::Result<()> {
        Ok(termios::tcsetattr(
            &self.fd,
            OptionalActions::Now,
            attributes,
        )?)
    }

    pub(crate) fn window_size(&self) -> io::Result<WindowSize> {
        window_size(&self.fd)
    }

    /// Reads available bytes in raw mode, waiting up to `timeout` and returning `0` on timeout.
    pub(crate) fn read_timeout(&self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        if self.pollable {
            let mut fds = [PollFd::new(&self.fd, PollFlags::IN)];
            let timeout = timespec(timeout);
            match poll(&mut fds, Some(&timeout)) {
                Ok(0) | Err(rustix::io::Errno::INTR) => return Ok(0),
                Ok(_) => {}
                Err(errno) => return Err(errno.into()),
            }
            return match read(&self.fd, buf)? {
                0 => Err(io::ErrorKind::UnexpectedEof.into()),
                count => Ok(count),
            };
        }
        // Fallback for non-pollable devices (macOS /dev/tty): use termios VMIN=0 / VTIME (tenths of a second).
        let mut timed = self.attributes()?;
        let blocking = timed.clone();
        let tenths = timeout.as_millis().div_ceil(100).clamp(1, 255);
        timed.special_codes[SpecialCodeIndex::VMIN] = 0;
        timed.special_codes[SpecialCodeIndex::VTIME] = u8::try_from(tenths).unwrap_or(u8::MAX);
        self.set_attributes(&timed)?;
        let result = read(&self.fd, buf);
        self.set_attributes(&blocking)?;
        result
    }
}

impl AsFd for Tty {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

fn read(fd: &OwnedFd, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match rustix::io::read(fd, &mut *buf) {
            Ok(count) => return Ok(count),
            Err(rustix::io::Errno::INTR) => {}
            Err(errno) => return Err(errno.into()),
        }
    }
}

/// Creates a `CLOEXEC` pipe so child processes never inherit the wake-up ends.
pub(crate) fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let (read, write) = rustix::pipe::pipe()?;
    for end in [&read, &write] {
        rustix::io::fcntl_setfd(end, rustix::io::FdFlags::CLOEXEC)?;
    }
    Ok((read, write))
}

pub(crate) fn timespec(duration: Duration) -> Timespec {
    Timespec {
        tv_sec: duration.as_secs().try_into().unwrap_or(i64::MAX),
        tv_nsec: duration.subsec_nanos().into(),
    }
}

/// Re-opens the tty referenced by `stream` via `ttyname` for an independent file description,
/// falling back to `dup` if the device path is inaccessible (e.g., inside a minimal container).
fn reopen(stream: BorrowedFd<'_>) -> Result<OwnedFd, TtyError> {
    let flags = OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC;
    let by_name = termios::ttyname(stream, Vec::new())
        .ok()
        .and_then(|name| rustix::fs::open(&name, flags, Mode::empty()).ok());
    match by_name {
        Some(fd) => Ok(fd),
        None => rustix::io::fcntl_dupfd_cloexec(stream, 0).map_err(|errno| TtyError::Io {
            action: "duplicate terminal file descriptor",
            source: errno.into(),
        }),
    }
}

/// Queries the controlling terminal's window size (`/dev/tty`) without opening a full session.
///
/// # Errors
///
/// Returns an I/O error if the process has no controlling terminal or `TIOCGWINSZ` fails.
pub fn controlling_window_size() -> io::Result<WindowSize> {
    let flags = OFlags::RDONLY | OFlags::NOCTTY | OFlags::CLOEXEC;
    let tty = rustix::fs::open("/dev/tty", flags, Mode::empty())?;
    window_size(&tty)
}

pub(crate) fn window_size(fd: impl AsFd) -> io::Result<WindowSize> {
    let size = termios::tcgetwinsize(fd)?;
    Ok(WindowSize::from_kernel(
        size.ws_col,
        size.ws_row,
        size.ws_xpixel,
        size.ws_ypixel,
    ))
}

fn same_device(a: BorrowedFd<'_>, b: &OwnedFd) -> bool {
    match (rustix::fs::fstat(a), rustix::fs::fstat(b)) {
        (Ok(a), Ok(b)) => a.st_rdev == b.st_rdev,
        _ => false,
    }
}

/// Checks whether `poll` supports `fd` (macOS reports `POLLNVAL` on `/dev/tty`).
fn is_pollable(fd: &OwnedFd) -> bool {
    let mut fds = [PollFd::new(fd, PollFlags::IN)];
    match poll(&mut fds, Some(&timespec(Duration::ZERO))) {
        Ok(_) => !fds[0].revents().contains(PollFlags::NVAL),
        Err(_) => false,
    }
}

#[must_use]
pub(crate) fn raw_attributes(original: &Termios) -> Termios {
    let mut raw = original.clone();
    raw.make_raw();
    raw.special_codes[SpecialCodeIndex::VMIN] = 1;
    raw.special_codes[SpecialCodeIndex::VTIME] = 0;
    raw
}

/// Terminal window dimensions in cells and (when reported) device pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowSize {
    /// Grid size in columns and rows.
    pub grid: GridSize,
    /// Text-area size in device pixels, if known.
    pub pixels: Option<PixelSize>,
}

impl WindowSize {
    /// Creates a `WindowSize`, treating zero pixel dimensions as `None` (unknown).
    #[must_use]
    pub fn new(grid: GridSize, pixels: PixelSize) -> Self {
        Self {
            grid,
            pixels: (!pixels.is_empty()).then_some(pixels),
        }
    }

    /// Creates a `WindowSize` from raw `TIOCGWINSZ` values.
    #[must_use]
    pub fn from_kernel(cols: u16, rows: u16, width_px: u16, height_px: u16) -> Self {
        Self::new(
            GridSize::new(cols, rows),
            PixelSize::new(width_px.into(), height_px.into()),
        )
    }

    /// Estimates cell pixel dimensions by dividing `pixels` by `grid` (flooring partial-cell
    /// padding that Ghostty can include right after a resize).
    #[must_use]
    pub fn cell_size(&self) -> Option<CellSize> {
        let pixels = self.pixels?;
        let width = pixels.width.checked_div(self.grid.cols.into())?;
        let height = pixels.height.checked_div(self.grid.rows.into())?;
        (width > 0 && height > 0).then(|| CellSize::new(width, height))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn window_sizes() {
        let size = WindowSize::from_kernel(200, 56, 3204, 1910);
        assert_eq!(size.grid, GridSize::new(200, 56));
        assert_eq!(size.pixels, Some(PixelSize::new(3204, 1910)));
        // Rounding down drops the partial cell Ghostty reports after a resize.
        assert_eq!(size.cell_size(), Some(CellSize::new(16, 34)));
        let unknown = WindowSize::from_kernel(80, 24, 0, 0);
        assert_eq!((unknown.pixels, unknown.cell_size()), (None, None));
        assert_eq!(WindowSize::from_kernel(0, 0, 800, 600).cell_size(), None);
        assert_eq!(WindowSize::from_kernel(80, 24, 40, 600).cell_size(), None);
    }

    #[test]
    fn errors_name_the_problem() {
        assert!(
            TtyError::NotATerminal
                .to_string()
                .starts_with("no interactive terminal found")
        );
        let error = TtyError::Io {
            action: "open /dev/tty",
            source: io::Error::from(io::ErrorKind::PermissionDenied),
        };
        assert!(error.to_string().starts_with("failed to open /dev/tty: "));
        assert!(std::error::Error::source(&error).is_some());
    }

    #[test]
    fn timed_reads_tell_the_end_of_the_input_from_silence() {
        let (input, output) = pipe().unwrap();
        let tty = Tty::from_fd(input);
        assert!(tty.is_pollable());
        let mut buf = [0; 8];
        let short = Duration::from_millis(10);
        assert_eq!(tty.read_timeout(&mut buf, short).unwrap(), 0);
        rustix::io::write(&output, b"ab").unwrap();
        assert_eq!(tty.read_timeout(&mut buf, short).unwrap(), 2);
        drop(output);
        let started = Instant::now();
        let error = tty
            .read_timeout(&mut buf, Duration::from_secs(10))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn timespecs_saturate() {
        let spec = timespec(Duration::from_millis(1_500));
        assert_eq!((spec.tv_sec, spec.tv_nsec), (1, 500_000_000));
        assert_eq!(timespec(Duration::MAX).tv_sec, i64::MAX);
    }
}
