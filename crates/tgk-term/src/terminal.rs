//! Interactive terminal session management.

use std::fmt;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rustix::termios::Termios;
use tgk_protocol::sequence;

use crate::capabilities::{Capabilities, Environment};
use crate::event::{BatchId, EventSink};
use crate::input::{DEFAULT_PASTE_LIMIT, Decoder};
use crate::mode::{ActiveModes, Mode, write_undo};
use crate::reader::Reader;
use crate::signal::SignalThread;
use crate::tty::{Tty, TtyError, WindowSize, raw_attributes};
use crate::writer::{Batch, TrySubmitError, WriteError, Writer};
use crate::{probe, restore};

/// Guards against opening more than one [`Terminal`] session per process.
static OPEN: AtomicBool = AtomicBool::new(false);

/// Default startup probe timeout for a local terminal.
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// Default startup probe timeout in an SSH session, where network round-trip latency adds to
/// terminals that can take up to 300 ms to respond locally. Only an unresponsive terminal waits
/// the full timeout.
const REMOTE_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Configuration options for opening a [`Terminal`] session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// `None` selects [`PROBE_TIMEOUT`] locally or [`REMOTE_PROBE_TIMEOUT`] over SSH.
    probe_timeout: Option<Duration>,
    escape_timeout: Duration,
    paste_limit: usize,
    close_timeout: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            probe_timeout: None,
            escape_timeout: Duration::from_millis(50),
            paste_limit: DEFAULT_PASTE_LIMIT,
            close_timeout: Duration::from_millis(500),
        }
    }
}

impl Options {
    /// Sets how long the startup capability probe waits for terminal replies (default: 500 ms
    /// locally, or 2 s in an SSH session).
    #[must_use]
    pub fn probe_timeout(mut self, timeout: Duration) -> Self {
        self.probe_timeout = Some(timeout);
        self
    }

    /// Sets how long a lone `ESC` waits before resolving as a legacy Escape key (default: 50 ms).
    #[must_use]
    pub fn escape_timeout(mut self, timeout: Duration) -> Self {
        self.escape_timeout = timeout;
        self
    }

    /// Sets the maximum accepted bracketed paste size in bytes (default: 4 MiB).
    #[must_use]
    pub fn paste_limit(mut self, bytes: usize) -> Self {
        self.paste_limit = bytes;
        self
    }

    /// Sets how long shutdown and suspend wait for output to flush and drain (default: 500 ms).
    #[must_use]
    pub fn close_timeout(mut self, timeout: Duration) -> Self {
        self.close_timeout = timeout;
        self
    }
}

/// Error returned when [`Terminal::open`] fails.
#[derive(Debug)]
#[non_exhaustive]
pub enum OpenError {
    /// Another [`Terminal`] session is already open in this process.
    AlreadyOpen,
    /// No interactive terminal was found, or opening the tty failed.
    Tty(TtyError),
    /// An OS or thread-setup step failed while initializing the session.
    Io {
        /// Short description of the step that failed.
        action: &'static str,
        /// Underlying I/O error.
        source: io::Error,
    },
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyOpen => f.write_str("a terminal session is already open in this process"),
            Self::Tty(error) => error.fmt(f),
            Self::Io { action, source } => write!(f, "failed to {action}: {source}"),
        }
    }
}

impl std::error::Error for OpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::AlreadyOpen => None,
            Self::Tty(error) => Some(error),
            Self::Io { source, .. } => Some(source),
        }
    }
}

impl From<TtyError> for OpenError {
    fn from(error: TtyError) -> Self {
        Self::Tty(error)
    }
}

fn io_error(action: &'static str) -> impl FnOnce(io::Error) -> OpenError {
    move |source| OpenError::Io { action, source }
}

/// An active interactive terminal session.
///
/// Opening a `Terminal` switches the tty to raw mode, probes [`Capabilities`], and spawns three
/// background threads (input decoder, serialized output writer, and signal handler). Incoming
/// events go to the [`EventSink`] passed to [`Terminal::open`], while outgoing bytes are queued
/// via [`Terminal::submit`].
///
/// Modes entered via [`Terminal::enter`] are automatically undone in reverse order and termios
/// settings are restored on [`Terminal::close`], drop, panics (via a chained panic hook), or a
/// second termination signal. While open, termination signals arrive as
/// [`TermEvent::Signal`](crate::TermEvent::Signal) instead of terminating the process immediately.
///
/// ```no_run
/// use std::sync::mpsc;
/// use tgk_term::{Mode, Options, TermEvent, Terminal};
///
/// let (events, received) = mpsc::channel::<TermEvent>();
/// let mut terminal = Terminal::open(Options::default(), events)?;
/// if terminal.capabilities().graphics.is_supported() {
///     terminal.enter(Mode::HiddenCursor)?;
/// }
/// for event in received.iter().take(1) {
///     println!("{event:?}");
/// }
/// terminal.close()?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug)]
pub struct Terminal {
    tty: Tty,
    original: Termios,
    capabilities: Capabilities,
    modes: Vec<Mode>,
    writer: Writer,
    reader: Reader,
    signals: SignalThread,
    active: Arc<ActiveModes>,
    options: Options,
    closed: bool,
}

impl Terminal {
    /// Opens the terminal, switches it to raw mode, runs the capability probe, and starts sending
    /// events to `sink`.
    ///
    /// # Errors
    ///
    /// Returns [`OpenError::AlreadyOpen`] if a session is already active, [`OpenError::Tty`] if no
    /// terminal is available, or [`OpenError::Io`] if raw-mode or thread setup fails (restoring
    /// original terminal settings before returning).
    pub fn open<S: EventSink>(options: Options, sink: S) -> Result<Self, OpenError> {
        if OPEN.swap(true, Ordering::SeqCst) {
            return Err(OpenError::AlreadyOpen);
        }
        let terminal = Self::set_up(options, sink);
        if terminal.is_err() {
            OPEN.store(false, Ordering::SeqCst);
        }
        terminal
    }

    fn set_up<S: EventSink>(options: Options, sink: S) -> Result<Self, OpenError> {
        let tty = Tty::open()?;
        let original = tty
            .attributes()
            .map_err(io_error("read terminal settings"))?;
        let emergency = tty
            .duplicate()
            .map_err(io_error("duplicate terminal file descriptor"))?;
        tty.set_attributes(&raw_attributes(&original))
            .map_err(io_error("enable raw mode"))?;
        restore::arm(emergency, original.clone());
        match Self::start(tty, original.clone(), options, sink) {
            Ok(terminal) => Ok(terminal),
            Err((tty, error)) => {
                let _ = tty.set_attributes(&original);
                restore::disarm();
                Err(error)
            }
        }
    }

    fn start<S: EventSink>(
        tty: Tty,
        original: Termios,
        options: Options,
        sink: S,
    ) -> Result<Self, (Tty, OpenError)> {
        let mut decoder = Decoder::with_paste_limit(options.paste_limit);
        let environment = Environment::current();
        let timeout = options.probe_timeout.unwrap_or(if environment.ssh {
            REMOTE_PROBE_TIMEOUT
        } else {
            PROBE_TIMEOUT
        });
        let (capabilities, pending) = probe::run(&tty, timeout, environment, &mut decoder);
        decoder.set_extended_cursor_reports(capabilities.extended_cursor_reports);
        decoder.set_mouse_point_scale(capabilities.mouse_point_scale());
        let duplicate = |tty: &Tty| {
            tty.duplicate()
                .map_err(io_error("duplicate terminal file descriptor"))
        };
        let threads = (|| {
            let writer = Writer::start(duplicate(&tty)?, sink.clone())
                .map_err(io_error("start writer thread"))?;
            restore::set_writer(writer.control());
            let active = Arc::new(ActiveModes::default());
            let reader = Reader::start(
                duplicate(&tty)?,
                tty.is_pollable(),
                decoder,
                pending,
                options.escape_timeout,
                Arc::clone(&active),
                sink.clone(),
            )
            .map_err(io_error("start input thread"))?;
            let signals = SignalThread::start(sink, duplicate(&tty)?, Arc::clone(&active))
                .map_err(io_error("start signal thread"))?;
            Ok((writer, reader, signals, active))
        })();
        match threads {
            Ok((writer, reader, signals, active)) => Ok(Self {
                tty,
                original,
                capabilities,
                modes: Vec::new(),
                writer,
                reader,
                signals,
                active,
                options,
                closed: false,
            }),
            Err(error) => Err((tty, error)),
        }
    }

    /// Returns the capabilities discovered during startup probing.
    #[must_use]
    pub fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    /// Returns `true` if `stdout` points to this terminal (not redirected to a file or pipe).
    #[must_use]
    pub fn stdout_is_terminal(&self) -> bool {
        self.tty.stdout_is_terminal()
    }

    /// Appends a cursor position query to `out`, choosing `DECXCPR` (`CSI ? 6 n`) when supported
    /// or falling back to plain `CPR` (`CSI 6 n`).
    ///
    /// When using plain `CPR`, this increments the input thread's expected-reply counter so the
    /// reply isn't misread as legacy modified F3. Always submit `out` after calling this method.
    pub fn query_cursor_position(&self, out: &mut Vec<u8>) {
        if self.capabilities.extended_cursor_reports {
            sequence::query_cursor_position(out);
        } else {
            self.active.cursor_reports.fetch_add(1, Ordering::SeqCst);
            sequence::query_plain_cursor_position(out);
        }
    }

    /// Enables `mode` and pushes it onto the undo stack so it is reversed on close or panic.
    ///
    /// # Errors
    ///
    /// Returns [`WriteError`] if the writer thread has failed or stopped; the mode is not recorded.
    pub fn enter(&mut self, mode: Mode) -> Result<BatchId, WriteError> {
        let mut batch = self.writer.batch(0);
        mode.write_enter(&mut batch);
        // Record the mode before writing so emergency restore knows to undo it if anything panics.
        self.modes.push(mode);
        self.modes_changed();
        let result = self.writer.submit(batch);
        if result.is_err() {
            self.modes.pop();
            self.modes_changed();
        }
        result
    }

    /// Undoes and pops the most recently entered [`Mode`], returning it if the stack was non-empty.
    ///
    /// # Errors
    ///
    /// Returns [`WriteError`] if the writer thread cannot accept the leave sequence; the mode
    /// remains on the stack.
    pub fn leave(&mut self) -> Result<Option<Mode>, WriteError> {
        let Some(&mode) = self.modes.last() else {
            return Ok(None);
        };
        let mut batch = self.writer.batch(0);
        mode.write_leave(&mut batch);
        self.writer.submit(batch)?;
        self.modes.pop();
        self.modes_changed();
        Ok(Some(mode))
    }

    fn modes_changed(&self) {
        restore::set_modes(&self.modes);
        self.active.set(&self.modes);
    }

    /// Borrows an empty output [`Batch`] from the buffer pool (preferring the smallest free buffer).
    #[must_use]
    pub fn batch(&mut self) -> Batch {
        self.writer.batch(0)
    }

    /// Borrows an empty output [`Batch`] sized for roughly `len` bytes from the buffer pool.
    #[must_use]
    pub fn batch_for(&mut self, len: usize) -> Batch {
        self.writer.batch(len)
    }

    /// Returns an unused [`Batch`] to the buffer pool for reuse.
    pub fn recycle(&mut self, batch: Batch) {
        self.writer.recycle(batch);
    }

    /// Pre-allocates pooled buffers so `count` in-flight batches of `len` bytes can be written
    /// without heap allocations (capped at 64 pooled buffers).
    pub fn reserve_batches(&mut self, count: usize, len: usize) {
        self.writer.reserve(count, len);
    }

    /// Submits `batch` to the writer thread, blocking if the output queue is full.
    ///
    /// Batches are written atomically in FIFO order, and each completion emits
    /// [`TermEvent::Written`](crate::TermEvent::Written).
    ///
    /// # Errors
    ///
    /// Returns [`WriteError`] if writing to the terminal failed or the writer has stopped.
    pub fn submit(&mut self, batch: Batch) -> Result<BatchId, WriteError> {
        self.writer.submit(batch)
    }

    /// Non-blocking variant of [`Terminal::submit`] for event loops that must never block on tty I/O.
    ///
    /// # Errors
    ///
    /// Returns [`TrySubmitError::Full`] with the batch returned intact if the queue is full, or
    /// [`TrySubmitError::Write`] if the writer has failed or stopped.
    pub fn try_submit(&mut self, batch: Batch) -> Result<BatchId, TrySubmitError> {
        self.writer.try_submit(batch)
    }

    /// Queries the current terminal window size from the kernel (`TIOCGWINSZ`).
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the `ioctl` fails.
    pub fn window_size(&self) -> io::Result<WindowSize> {
        self.tty.window_size()
    }

    /// Restores the terminal, sends `SIGTSTP` to suspend the process group (like Ctrl-Z), and
    /// re-enters raw mode and all active modes upon `SIGCONT`.
    ///
    /// Callers should redraw the screen after this returns. If no job-control shell owns the
    /// process group, the stop signal is ignored and this returns immediately.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if restoring/re-entering raw mode fails or the writer has stopped.
    pub fn suspend(&mut self) -> io::Result<()> {
        let timeout = self.options.close_timeout;
        self.reader.begin_drain();
        if let Err(error) = self.submit_hand_back() {
            self.reader.end_drain();
            return Err(io::Error::other(error));
        }
        self.reader.wait_drained(timeout);
        self.writer.flush(timeout);
        self.tty.set_attributes(&self.original)?;
        rustix::process::kill_current_process_group(rustix::process::Signal::TSTP)?;
        self.tty.set_attributes(&raw_attributes(&self.original))?;
        let mut batch = self.writer.batch(0);
        for mode in &self.modes {
            mode.write_enter(&mut batch);
        }
        self.writer.submit(batch).map_err(io::Error::other)?;
        Ok(())
    }

    /// Undoes all entered modes, drains pending terminal replies, restores termios settings, and
    /// shuts down the background threads.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if restoring the original termios settings fails (for example, after a
    /// terminal hangup).
    pub fn close(mut self) -> io::Result<()> {
        self.shut_down()
    }

    /// Emits mode-undo sequences followed by an operating-status fence (`CSI 5 n`, wrapped for
    /// tmux when needed) so the reader can drain all in-flight replies before handing control back
    /// to the shell.
    fn submit_hand_back(&mut self) -> Result<BatchId, WriteError> {
        let mut batch = self.writer.batch(0);
        write_undo(&self.modes, &mut batch);
        self.capabilities
            .framing()
            .write(&mut batch, sequence::query_operating_status);
        self.writer.submit(batch)
    }

    fn shut_down(&mut self) -> io::Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.reader.begin_closing();
        if restore::restored() {
            // A panic restored the terminal already; it must not be touched again.
            self.reader.finish(Duration::ZERO);
        } else {
            let timeout = match self.submit_hand_back() {
                Ok(_) => self.options.close_timeout,
                Err(_) => Duration::ZERO,
            };
            self.reader.finish(timeout);
        }
        self.writer.finish(self.options.close_timeout);
        let result = self.tty.set_attributes(&self.original);
        self.modes.clear();
        restore::disarm();
        self.signals.stop();
        OPEN.store(false, Ordering::SeqCst);
        result
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.shut_down();
    }
}
