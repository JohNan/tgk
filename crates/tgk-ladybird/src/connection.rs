//! Child process management and dedicated socket I/O threads for `tgk-ladybird-host`.
//!
//! The host receives the control socket as its stdin, and dedicated reader/writer threads handle
//! all blocking socket I/O so callers never stall on the host.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::error::LadybirdError;
use crate::protocol::wire::DecodeError;
use crate::protocol::{FromHost, HEADER_LEN, ReleaseSlot, ToHost, parse_header};

/// Startup timeout for the host's initial hello (cold starts load hundreds of MiB of shared
/// libraries).
const HELLO_TIMEOUT: Duration = Duration::from_secs(15);

/// Allowlist of environment variables forwarded to the host process.
const KEPT_VARIABLES: [&str; 12] = [
    "HOME",
    "USER",
    "LOGNAME",
    "PATH",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
];

#[derive(Debug, Clone, Default)]
pub(crate) struct Spawn {
    pub(crate) log: Option<PathBuf>,
    pub(crate) hide_scrollbars: bool,
}

#[derive(Debug)]
pub(crate) enum Outgoing {
    Message(Vec<u8>),
    /// Fast path for releasing a ring slot without allocating a buffer per frame.
    Release {
        generation: u32,
        slot: u32,
    },
    /// Tells the writer thread to stop immediately even if other senders are still alive.
    Close,
}

#[derive(Debug)]
pub(crate) enum Incoming {
    Message(FromHost),
    /// Connection closed; `None` indicates an intentional shutdown by `tgk`.
    Ended(Option<LadybirdError>),
}

pub(crate) struct Connection {
    path: PathBuf,
    child: Child,
    outgoing: Option<Sender<Outgoing>>,
    /// Kept so `shutdown` can unblock the reader and writer threads if the host stalls.
    socket: UnixStream,
    stopping: Arc<AtomicBool>,
    writer: Option<JoinHandle<()>>,
    reader: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("path", &self.path)
            .field("pid", &self.child.id())
            .finish_non_exhaustive()
    }
}

impl Connection {
    /// Spawns `tgk-ladybird-host` at `path` and starts its reader and writer threads.
    ///
    /// `handler` receives messages on the reader thread until it returns `false` or the socket
    /// closes, followed by a single [`Incoming::Ended`].
    pub(crate) fn spawn<H: FnMut(Incoming) -> bool + Send + 'static>(
        path: &Path,
        options: &Spawn,
        handler: impl FnOnce(Sender<Outgoing>) -> H,
    ) -> Result<Self, LadybirdError> {
        let (socket, theirs) = UnixStream::pair().map_err(|source| LadybirdError::Io {
            action: "create control socket",
            source,
        })?;
        let output = match &options.log {
            Some(log) => File::options()
                .create(true)
                .append(true)
                .open(log)
                .map_err(|source| LadybirdError::Io {
                    action: "open Ladybird host log",
                    source,
                })?,
            None => File::options()
                .write(true)
                .open("/dev/null")
                .map_err(|source| LadybirdError::Io {
                    action: "open /dev/null",
                    source,
                })?,
        };
        let errors = output.try_clone().map_err(|source| LadybirdError::Io {
            action: "clone Ladybird host log handle",
            source,
        })?;
        let io = |source| LadybirdError::Io {
            action: "clone control socket",
            source,
        };
        let reading = socket.try_clone().map_err(io)?;
        let writing = socket.try_clone().map_err(io)?;
        let mut command = Command::new(path);
        command
            .arg("--temporary-profile")
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .stdout(Stdio::from(output))
            .stderr(Stdio::from(errors))
            .env_clear()
            .envs(kept_environment());
        if options.hide_scrollbars {
            command.arg("--hide-scrollbars");
        }
        let mut child = command.spawn().map_err(|source| LadybirdError::Spawn {
            path: path.to_owned(),
            source,
        })?;
        let stopping = Arc::new(AtomicBool::new(false));
        let (outgoing, queue) = mpsc::channel();
        let handler = handler(outgoing.clone());
        let threads = std::thread::Builder::new()
            .name("tgk-ladybird-writer".to_owned())
            .spawn(move || write_loop(writing, &queue))
            .and_then(|writer| {
                let stopping = Arc::clone(&stopping);
                let path = path.to_owned();
                let reader = std::thread::Builder::new()
                    .name("tgk-ladybird-reader".to_owned())
                    .spawn(move || read_loop(reading, &path, &stopping, handler))?;
                Ok((writer, reader))
            });
        let (writer, reader) = match threads {
            Ok(threads) => threads,
            Err(source) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(LadybirdError::Io {
                    action: "spawn Ladybird I/O threads",
                    source,
                });
            }
        };
        Ok(Self {
            path: path.to_owned(),
            child,
            outgoing: Some(outgoing),
            socket,
            stopping,
            writer: Some(writer),
            reader: Some(reader),
        })
    }

    pub(crate) fn outgoing(&self) -> Option<&Sender<Outgoing>> {
        self.outgoing.as_ref()
    }

    /// Requests a graceful host shutdown, kills the process after `timeout`, and joins both I/O
    /// threads.
    pub(crate) fn shutdown(&mut self, timeout: Duration) {
        if self.outgoing.is_none() {
            return;
        }
        self.stopping.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + timeout;
        let _ = queue(
            self.outgoing(),
            &ToHost::Shutdown(crate::protocol::Shutdown {}),
        );
        if let Some(outgoing) = self.outgoing.take() {
            let _ = outgoing.send(Outgoing::Close);
        }
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        // Shutting down the socket unblocks both threads even if a helper briefly holds the peer
        // fd open or the host stopped reading while the writer was mid-write.
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.shutdown(Duration::from_secs(2));
    }
}

pub(crate) fn queue(
    outgoing: Option<&Sender<Outgoing>>,
    message: &ToHost,
) -> Result<(), LadybirdError> {
    let outgoing = outgoing.ok_or(LadybirdError::Stopped)?;
    let mut bytes = Vec::new();
    message.encode(&mut bytes)?;
    outgoing
        .send(Outgoing::Message(bytes))
        .map_err(|_| LadybirdError::Exited { status: None })
}

fn kept_environment() -> impl Iterator<Item = (&'static str, OsString)> {
    KEPT_VARIABLES
        .into_iter()
        .filter_map(|name| std::env::var_os(name).map(|value| (name, value)))
}

fn write_loop(mut socket: UnixStream, queue: &Receiver<Outgoing>) {
    let mut release = Vec::with_capacity(16);
    for outgoing in queue {
        let bytes = match outgoing {
            Outgoing::Close => return,
            Outgoing::Message(bytes) => bytes,
            Outgoing::Release { generation, slot } => {
                release.clear();
                ToHost::ReleaseSlot(ReleaseSlot { generation, slot })
                    .encode(&mut release)
                    .expect("ReleaseSlot always fits within MAX_MESSAGE_LEN");
                if socket.write_all(&release).is_err() {
                    return;
                }
                continue;
            }
        };
        if socket.write_all(&bytes).is_err() {
            return;
        }
    }
}

fn read_loop(
    mut socket: UnixStream,
    path: &Path,
    stopping: &AtomicBool,
    mut handler: impl FnMut(Incoming) -> bool,
) {
    let mut payload = Vec::new();
    let _ = socket.set_read_timeout(Some(HELLO_TIMEOUT));
    let mut first = true;
    let end = loop {
        match read_message(&mut socket, &mut payload) {
            Ok(Some(message)) => {
                if first {
                    first = false;
                    let _ = socket.set_read_timeout(None);
                }
                if !handler(Incoming::Message(message)) {
                    let _ = socket.shutdown(std::net::Shutdown::Both);
                    return;
                }
            }
            Ok(None) | Err(_) if stopping.load(Ordering::SeqCst) => break None,
            Err(ReadError::Io(error))
                if first
                    && matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
            {
                break Some(LadybirdError::NoHello {
                    path: path.to_owned(),
                });
            }
            Ok(None) | Err(ReadError::Io(_)) if first => {
                break Some(LadybirdError::NotStarted {
                    path: path.to_owned(),
                });
            }
            Ok(None) | Err(ReadError::Io(_)) => break Some(LadybirdError::Exited { status: None }),
            // Ignore unknown message types so a newer minor host version stays forward-compatible.
            Err(ReadError::Protocol(DecodeError::UnknownType(_))) => {}
            Err(ReadError::Protocol(error)) => break Some(LadybirdError::Protocol(error)),
        }
    };
    let _ = socket.shutdown(std::net::Shutdown::Both);
    let _ = handler(Incoming::Ended(end));
}

enum ReadError {
    Io(io::Error),
    Protocol(DecodeError),
}

fn read_message(
    socket: &mut UnixStream,
    payload: &mut Vec<u8>,
) -> Result<Option<FromHost>, ReadError> {
    let mut header = [0; HEADER_LEN];
    match socket.read_exact(&mut header) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(ReadError::Io(error)),
    }
    let (code, len) = parse_header(header).map_err(ReadError::Protocol)?;
    payload.resize(len, 0);
    socket.read_exact(payload).map_err(ReadError::Io)?;
    FromHost::decode(code, payload)
        .map(Some)
        .map_err(ReadError::Protocol)
}
