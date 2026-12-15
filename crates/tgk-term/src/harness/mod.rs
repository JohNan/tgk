//! Pseudo-terminal test harness backed by a scripted terminal emulator.
//!
//! [`Harness`] allocates a pty, spawns the target program or closure in its own session, and runs
//! an in-process scripted terminal defined by a [`Profile`] (Ghostty, kitty, tmux, or plain xterm).
//! It records all program output and lets tests inject input, resize the window, and send signals.
//!
//! Because safe Rust cannot call `setsid` + `TIOCSCTTY` directly inside `std::process::Command`,
//! the harness re-executes the current test binary as a child process that detaches into a new
//! session before running the program or closure. Consequently, each `#[test]` may invoke the
//! harness at most once and must run under standard `libtest` (which names the thread after the test).
//!
//! ```no_run
//! use std::time::Duration;
//! use tgk_term::harness::{Harness, Profile};
//!
//! // In a #[test] function:
//! let session = Harness::new(Profile::ghostty()).spawn("tg", &["doctor"])?;
//! let outcome = session.wait(Duration::from_secs(10))?;
//! assert!(outcome.status.success());
//! assert!(String::from_utf8_lossy(&outcome.output).contains("ghostty 1.4.0"));
//! # Ok::<(), std::io::Error>(())
//! ```

mod emulator;
mod profile;

use std::cell::Cell;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::panic::{self, AssertUnwindSafe};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;
use rustix::process::{Pid, Signal};
use rustix::pty::{self, OpenptFlags};
use rustix::termios::{self, Termios, Winsize};
use tgk_core::{CellSize, GridSize};

use self::emulator::Emulator;
pub use self::profile::{ErrorStyle, GraphicsProfile, Profile, Transports};
use crate::capabilities::Environment;
use crate::tty::{pipe, timespec};

const ROLE: &str = "TGK_HARNESS_ROLE";
const PROGRAM: &str = "TGK_HARNESS_PROGRAM";
const ARG: &str = "TGK_HARNESS_ARG_";
const CONTROLLING: &str = "TGK_HARNESS_CONTROLLING";

/// Sentinel written to the slave side after the child exits so the reader sees EOF cleanly.
const END: &[u8] = b"\x1b_tgk-harness-end\x1b\\";

thread_local! {
    static USED: Cell<bool> = const { Cell::new(false) };
}

/// Simulated bandwidth and round-trip latency between the program and the scripted terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Link {
    /// Maximum read throughput in bytes per second (applies backpressure via the pty buffer).
    pub bytes_per_second: u64,
    /// Delay added before terminal replies reach the program.
    pub latency: Duration,
}

/// Builder for launching a program or closure inside a scripted pseudo-terminal [`Session`].
#[derive(Debug, Clone)]
#[must_use]
pub struct Harness {
    profile: Profile,
    grid: GridSize,
    controlling: bool,
    env: Vec<(OsString, OsString)>,
    link: Option<Link>,
}

impl Harness {
    /// Creates a harness using `profile`, an 80×24 grid, and the pty as controlling terminal.
    pub fn new(profile: Profile) -> Self {
        Self {
            profile,
            grid: GridSize::new(80, 24),
            controlling: true,
            env: Vec::new(),
            link: None,
        }
    }

    /// Simulates a slow or high-latency transport link between the program and terminal.
    pub fn link(mut self, link: Link) -> Self {
        self.link = Some(link);
        self
    }

    /// Sets the initial window size in cells.
    pub fn size(mut self, cols: u16, rows: u16) -> Self {
        self.grid = GridSize::new(cols, rows);
        self
    }

    /// Controls whether the pty becomes the child's controlling terminal (default: `true`).
    pub fn controlling_terminal(mut self, on: bool) -> Self {
        self.controlling = on;
        self
    }

    /// Sets an extra environment variable on the spawned child process (on top of [`isolate`]).
    pub fn env(mut self, name: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.env
            .push((name.as_ref().to_owned(), value.as_ref().to_owned()));
        self
    }

    /// Spawns `program` with `args` attached to the scripted pseudo-terminal.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if creating the pty or spawning the child process fails.
    pub fn spawn(self, program: impl AsRef<OsStr>, args: &[&str]) -> io::Result<Session> {
        if std::env::var_os(ROLE).is_some() {
            child_session();
            let program = std::env::var_os(PROGRAM).unwrap_or_default();
            let args = (0..).map_while(|index| std::env::var_os(format!("{ARG}{index}")));
            let mut command = Command::new(&program);
            command.args(args);
            for (name, _) in std::env::vars_os() {
                if name.as_bytes().starts_with(b"TGK_HARNESS_") {
                    command.env_remove(name);
                }
            }
            let error = command.exec();
            let _ = writeln!(
                io::stderr(),
                "harness: failed to exec {}: {error}",
                program.display()
            );
            std::process::exit(127);
        }
        let mut command = vec![(OsString::from(PROGRAM), program.as_ref().to_owned())];
        for (index, arg) in args.iter().enumerate() {
            command.push((format!("{ARG}{index}").into(), OsString::from(arg)));
        }
        self.start(command)
    }

    /// Runs `child` inside a detached child process attached to the scripted pseudo-terminal.
    ///
    /// Exits with code `0` on normal return and `101` if `child` panics.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if creating the pty or spawning the child process fails.
    pub fn run(self, child: impl FnOnce()) -> io::Result<Session> {
        if std::env::var_os(ROLE).is_some() {
            child_session();
            let status = match panic::catch_unwind(AssertUnwindSafe(child)) {
                Ok(()) => 0,
                Err(_) => 101,
            };
            std::process::exit(status);
        }
        self.start(Vec::new())
    }

    fn start(self, command: Vec<(OsString, OsString)>) -> io::Result<Session> {
        if USED.replace(true) {
            return Err(io::Error::other("a test may only invoke Harness once"));
        }
        let test = std::thread::current()
            .name()
            .filter(|name| *name != "main")
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other("Harness can only run inside a libtest #[test]"))?;
        let (master, slave) = open_pty(self.grid, self.profile.cell_size)?;
        let mut child = Command::new(std::env::current_exe()?);
        isolate(&mut child);
        child
            .args([
                test.as_str(),
                "--exact",
                "--nocapture",
                "--test-threads=1",
                "-q",
            ])
            .env(ROLE, "child")
            .env(CONTROLLING, if self.controlling { "1" } else { "0" })
            // Silence libtest's stdout; child_session() wires stdout/stderr to the pty after setsid.
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::null());
        child.envs(command);
        child.envs(self.profile.environment.iter().copied());
        child.envs(self.env);
        let child = child.spawn()?;
        let emulator = Emulator::new(self.profile, self.grid);
        Session::start(child, master, slave, emulator, self.link)
    }
}

/// Strips ambient terminal, `TGK_*`, and color-override environment variables (`NO_COLOR`,
/// `CLICOLOR`, `CLICOLOR_FORCE`, `FORCE_COLOR`, `IGNORE_IS_TERMINAL`) from `command` so tests are
/// isolated from the developer's shell environment.
pub fn isolate(command: &mut Command) {
    let terminal = Environment::VARIABLES
        .into_iter()
        .chain(["GHOSTTY_RESOURCES_DIR"]);
    let color = [
        "NO_COLOR",
        "CLICOLOR",
        "CLICOLOR_FORCE",
        "FORCE_COLOR",
        "IGNORE_IS_TERMINAL",
    ];
    for name in terminal.chain(color) {
        command.env_remove(name);
    }
    for (name, _) in std::env::vars_os() {
        if name.as_bytes().starts_with(b"TGK_") {
            command.env_remove(name);
        }
    }
}

/// The child side: leaves the test runner's session, takes the pseudo-terminal, its standard
/// input, as the controlling terminal if asked to, and as standard output and error.
fn child_session() {
    let detached = rustix::process::setsid().map(|_| ());
    let controlling = std::env::var_os(CONTROLLING).is_some_and(|value| value == "1");
    let attached = if controlling {
        rustix::process::ioctl_tiocsctty(rustix::stdio::stdin())
    } else {
        Ok(())
    };
    let redirected = rustix::stdio::dup2_stdout(rustix::stdio::stdin())
        .and_then(|()| rustix::stdio::dup2_stderr(rustix::stdio::stdin()));
    if let Err(error) = detached.and(attached).and(redirected) {
        let _ = writeln!(io::stderr(), "harness: could not start a session: {error}");
        std::process::exit(126);
    }
}

/// Opens a pseudo-terminal of `grid`, returning its master and slave sides.
fn open_pty(grid: GridSize, cell: Option<CellSize>) -> io::Result<(OwnedFd, OwnedFd)> {
    let master = pty::openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
    // Programs that other tests start must not hold this session's terminal open.
    rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC)?;
    pty::grantpt(&master)?;
    pty::unlockpt(&master)?;
    let name = pty::ptsname(&master, Vec::new())?;
    let slave = rustix::fs::open(
        name.as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    set_size(&master, grid, cell)?;
    Ok((master, slave))
}

/// Sets the kernel's window size, with the pixel size a terminal with cells of `cell` reports,
/// or none.
fn set_size(fd: impl AsFd, grid: GridSize, cell: Option<CellSize>) -> io::Result<()> {
    let pixels = cell.map_or_default(|cell| grid.to_pixels(cell));
    let saturate = |value: u32| u16::try_from(value).unwrap_or(u16::MAX);
    let size = Winsize {
        ws_row: grid.rows,
        ws_col: grid.cols,
        ws_xpixel: saturate(pixels.width),
        ws_ypixel: saturate(pixels.height),
    };
    Ok(termios::tcsetwinsize(fd, size)?)
}

/// Active test session running a child process on a scripted pseudo-terminal.
#[derive(Debug)]
pub struct Session {
    child: Child,
    master: Arc<File>,
    /// Keep the slave fd open until `wait()` finishes so macOS doesn't discard unread output.
    slave: OwnedFd,
    shared: Arc<Shared>,
    wake: Option<OwnedFd>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Debug)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Debug)]
struct State {
    output: Vec<u8>,
    emulator: Emulator,
    ended: bool,
    closed: bool,
}

/// Final result captured when a [`Session`] finishes.
#[derive(Debug)]
pub struct Outcome {
    /// Child process exit status.
    pub status: ExitStatus,
    /// All bytes written to the pseudo-terminal by the child.
    pub output: Vec<u8>,
    /// Terminal termios attributes left behind when the child exited.
    pub termios: Termios,
}

impl Session {
    fn start(
        child: Child,
        master: OwnedFd,
        slave: OwnedFd,
        emulator: Emulator,
        link: Option<Link>,
    ) -> io::Result<Self> {
        let master = Arc::new(File::from(master));
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                output: Vec::new(),
                emulator,
                ended: false,
                closed: false,
            }),
            changed: Condvar::new(),
        });
        let (wake_read, wake) = pipe()?;
        let thread = std::thread::Builder::new()
            .name("tgk-harness".into())
            .spawn({
                let master = Arc::clone(&master);
                let shared = Arc::clone(&shared);
                move || play(&master, &shared, &wake_read, link)
            })?;
        Ok(Self {
            child,
            master,
            slave,
            shared,
            wake: Some(wake),
            thread: Some(thread),
        })
    }

    /// Sends raw `input` bytes to the child as if typed into the terminal.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if writing to the pty master fails.
    pub fn send(&self, input: &[u8]) -> io::Result<()> {
        (&*self.master).write_all(input)
    }

    /// Resizes the pty window (sending `SIGWINCH`) and emits an in-band resize report if enabled.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if `TIOCSWINSZ` or writing the in-band report fails.
    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        let grid = GridSize::new(cols, rows);
        let mut replies = Vec::new();
        let mut state = self.lock();
        set_size(&*self.master, grid, state.emulator.cell_size())?;
        state.emulator.resized(grid, &mut replies);
        self.send(&replies)
    }

    /// Sends a POSIX `signal` to the child process.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the process has already exited or cannot be signaled.
    pub fn signal(&self, signal: Signal) -> io::Result<()> {
        let pid = i32::try_from(self.child.id())
            .ok()
            .and_then(Pid::from_raw)
            .ok_or_else(|| io::Error::other("invalid child pid"))?;
        Ok(rustix::process::kill_process(pid, signal)?)
    }

    /// Freezes the scripted terminal for `duration`.
    ///
    /// During that time, the terminal answers nothing and stops reading after at most one more
    /// read. Tests use this to imitate a connection that hangs for a moment.
    pub fn stall(&self, duration: Duration) {
        let _state = self.lock();
        std::thread::sleep(duration);
    }

    /// Returns a snapshot of all bytes written by the child so far.
    #[must_use]
    pub fn output(&self) -> Vec<u8> {
        self.lock().output.clone()
    }

    /// Returns the number of output bytes captured so far (for [`Self::wait_for_after`]).
    #[must_use]
    pub fn output_len(&self) -> usize {
        self.lock().output.len()
    }

    /// Waits up to `timeout` for `needle` to appear anywhere in the child's output.
    #[must_use]
    pub fn wait_for(&self, needle: &[u8], timeout: Duration) -> bool {
        self.wait_for_after(0, needle, timeout)
    }

    /// Waits up to `timeout` for `needle` to appear in child output starting at byte offset `start`.
    #[must_use]
    pub fn wait_for_after(&self, start: usize, needle: &[u8], timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        let mut searched = start;
        loop {
            if state
                .output
                .get(searched..)
                .is_some_and(|written| find(written, needle).is_some())
            {
                return true;
            }
            // Overlap by `needle.len() - 1` so matches spanning chunk boundaries aren't missed.
            searched = state
                .output
                .len()
                .saturating_sub(needle.len().saturating_sub(1))
                .max(start);
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || state.closed {
                return false;
            }
            state = self.wait_change(state, remaining);
        }
    }

    /// Reads the current termios attributes from the pty master side.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if `tcgetattr` fails.
    pub fn termios(&self) -> io::Result<Termios> {
        Ok(termios::tcgetattr(&*self.master)?)
    }

    /// Waits up to `timeout` for the child to exit and its output to finish draining.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::TimedOut`] (killing the child first) if it does not exit or flush
    /// its output within `timeout`.
    pub fn wait(mut self, timeout: Duration) -> io::Result<Outcome> {
        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(status) = self.child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "child process timed out; output so far: {:?}",
                        String::from_utf8_lossy(&self.output())
                    ),
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        // Write the sentinel after child exit so we know when all child output has drained.
        let _ = rustix::io::write(&self.slave, END);
        {
            let mut state = self.lock();
            while !(state.ended || state.closed) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for child output to drain",
                    ));
                }
                state = self.wait_change(state, remaining);
            }
        }
        let termios = self.termios()?;
        self.stop_terminal();
        let output = std::mem::take(&mut self.lock().output);
        Ok(Outcome {
            status,
            output,
            termios,
        })
    }

    fn wait_change<'a>(
        &'a self,
        state: MutexGuard<'a, State>,
        timeout: Duration,
    ) -> MutexGuard<'a, State> {
        self.shared
            .changed
            .wait_timeout(state, timeout)
            .map_or_else(|poisoned| poisoned.into_inner().0, |(state, _)| state)
    }

    fn stop_terminal(&mut self) {
        // The terminal thread wakes when the pipe's write end closes.
        self.wake = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        self.stop_terminal();
    }
}

/// The terminal thread: reads the program's output, records it and answers queries, until
/// the program's side closes or `wake` does. Over a `link`, it reads no faster than the link
/// carries bytes, and holds its answers back for the link's latency.
fn play(master: &File, shared: &Shared, wake: &OwnedFd, link: Option<Link>) {
    let mut buf = vec![0; 64 * 1024];
    // When the link has carried what was read, so that more can be read.
    let mut readable_at = Instant::now();
    // Answers on their way, with when they arrive, in order.
    let mut answers: std::collections::VecDeque<(Instant, Vec<u8>)> =
        std::collections::VecDeque::new();
    loop {
        let now = Instant::now();
        while let Some((due, _)) = answers.front()
            && *due <= now
        {
            if let Some((_, bytes)) = answers.pop_front() {
                let _ = (&*master).write_all(&bytes);
            }
        }
        // Until the link has room for more, only the answers' arrival and the wake-up count.
        let waiting = readable_at > now;
        let mut fds = [
            PollFd::new(
                master,
                if waiting {
                    PollFlags::empty()
                } else {
                    PollFlags::IN
                },
            ),
            PollFd::new(wake, PollFlags::IN),
        ];
        let next = answers
            .front()
            .map(|(due, _)| *due)
            .into_iter()
            .chain(waiting.then_some(readable_at))
            .min();
        let timeout = next.map(|at| timespec(at.saturating_duration_since(now)));
        match poll(&mut fds, timeout.as_ref()) {
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(_) => return,
        }
        if !fds[1].revents().is_empty() {
            return;
        }
        if waiting || fds[0].revents().is_empty() {
            continue;
        }
        // A link carries a slice of a second's bytes at a time.
        let chunk = link.map_or(buf.len(), |link| {
            usize::try_from(link.bytes_per_second / 100)
                .unwrap_or(usize::MAX)
                .clamp(1, buf.len())
        });
        let count = match (&*master).read(&mut buf[..chunk]) {
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            // The program's side closed (EIO), or the device went away.
            Err(_) => 0,
        };
        // A pseudo-terminal gives a kilobyte or so a read: over a link, the slice is read
        // whole, as far as there is output, before the link pauses.
        let count = if link.is_some() && count > 0 {
            read_more(master, &mut buf[..chunk], count)
        } else {
            count
        };
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if count == 0 {
            state.closed = true;
        } else {
            let mut replies = Vec::new();
            record(&mut state, &buf[..count], &mut replies);
            match link {
                // Write replies before notifying waiters so test-driven input follows them in order.
                None if !replies.is_empty() => {
                    let _ = (&*master).write_all(&replies);
                }
                Some(link) => {
                    let now = Instant::now();
                    let nanos = u128::try_from(count).unwrap_or(u128::MAX) * 1_000_000_000
                        / u128::from(link.bytes_per_second.max(1));
                    let carried = Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX));
                    readable_at = now + carried;
                    if !replies.is_empty() {
                        answers.push_back((now + link.latency, replies));
                    }
                }
                None => {}
            }
        }
        shared.changed.notify_all();
        if count == 0 {
            return;
        }
    }
}

/// Reads more into `buf` after the `count` bytes already there, while more is ready at once,
/// and returns how much it holds.
fn read_more(master: &File, buf: &mut [u8], mut count: usize) -> usize {
    let now = timespec(Duration::ZERO);
    while count < buf.len() {
        let mut fds = [PollFd::new(master, PollFlags::IN)];
        if !matches!(poll(&mut fds, Some(&now)), Ok(1)) {
            break;
        }
        match (&*master).read(&mut buf[count..]) {
            Ok(0) | Err(_) => break,
            Ok(more) => count += more,
        }
    }
    count
}

/// Records output, lets the emulator answer it, and notes the end marker, which is not part
/// of the output.
fn record(state: &mut State, bytes: &[u8], replies: &mut Vec<u8>) {
    state.emulator.output(bytes, replies);
    // The marker may have begun in the previous read.
    let start = state.output.len().saturating_sub(END.len() - 1);
    state.output.extend_from_slice(bytes);
    if let Some(at) = find(&state.output[start..], END) {
        state.output.truncate(start + at);
        state.ended = true;
    }
}

/// Returns the starting byte index of the first occurrence of `needle` in `haystack`.
#[must_use]
pub fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_end_marker_ends_the_output_even_when_split() {
        let mut state = State {
            output: Vec::new(),
            emulator: Emulator::new(Profile::no_graphics(), GridSize::new(80, 24)),
            ended: false,
            closed: false,
        };
        let mut replies = Vec::new();
        record(&mut state, b"hello\x1b[c\x1b_tgk-har", &mut replies);
        assert!(!state.ended);
        record(&mut state, b"ness-end\x1b\\", &mut replies);
        assert!(state.ended);
        assert_eq!(state.output, b"hello\x1b[c");
        assert_eq!(replies, b"\x1b[?1;2c");
    }

    #[test]
    fn finds_needles() {
        assert_eq!(find(b"abcabc", b"ca"), Some(2));
        assert_eq!(find(b"abc", b"x"), None);
        assert_eq!(find(b"abc", b""), Some(0));
        assert_eq!(find(b"", b"a"), None);
    }
}
