//! Dedicated terminal writer thread with bounded backpressure and pooled [`Batch`] buffers.
//!
//! All terminal output while a session is open goes through this thread in complete, ordered
//! [`Batch`]es so escape sequences and chunked image uploads are never interleaved. Completed
//! buffers are recycled into a size-matched pool to avoid steady-state heap allocations.

use std::cmp::Reverse;
use std::io;
use std::ops::{Deref, DerefMut};
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, poll};
use rustix::io::Errno;

use crate::event::{BatchId, EventSink, TermEvent};

const QUEUE_LEN: usize = 8;
const POOL_LEN: usize = 8;
const MAX_POOL_LEN: usize = 64;
/// Upper bound per `write` syscall so emergency abandonment stops promptly.
const WRITE_SLICE: usize = 64 * 1024;

/// A pooled output buffer written atomically to the terminal.
///
/// Dereferences to `Vec<u8>` so sequence builders can append directly. Obtain one via
/// [`Terminal::batch`](crate::Terminal::batch) to reuse pooled allocations.
#[derive(Debug, Default)]
pub struct Batch {
    bytes: Vec<u8>,
}

impl Batch {
    /// Creates an empty batch backed by a fresh `Vec<u8>`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl From<Vec<u8>> for Batch {
    fn from(bytes: Vec<u8>) -> Self {
        Self { bytes }
    }
}

impl Deref for Batch {
    type Target = Vec<u8>;

    fn deref(&self) -> &Vec<u8> {
        &self.bytes
    }
}

impl DerefMut for Batch {
    fn deref_mut(&mut self) -> &mut Vec<u8> {
        &mut self.bytes
    }
}

/// Coordination flags shared with emergency restore to halt output cleanly on panic or signal.
#[derive(Debug, Default)]
pub(crate) struct WriterControl {
    abandoned: AtomicBool,
    busy: AtomicBool,
}

impl WriterControl {
    /// Signals the writer to stop and waits up to `timeout` for any in-flight `write` syscall to
    /// finish so emergency restore bytes don't collide mid-sequence.
    pub(crate) fn abandon(&self, timeout: Duration) {
        self.abandoned.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + timeout;
        while self.busy.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn is_abandoned(&self) -> bool {
        self.abandoned.load(Ordering::SeqCst)
    }

    fn begin_write(&self) -> bool {
        // Store `busy` before reading `abandoned` (reverse of `abandon`) so SeqCst guarantees
        // either `abandon` sees our write and waits, or we see abandonment and skip the write.
        self.busy.store(true, Ordering::SeqCst);
        if self.is_abandoned() {
            self.busy.store(false, Ordering::SeqCst);
            return false;
        }
        true
    }

    fn end_write(&self) {
        self.busy.store(false, Ordering::SeqCst);
    }
}

/// Error returned when submitting output to the terminal writer fails.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum WriteError {
    /// A previous terminal write failed; no further output will be written.
    Failed(Arc<io::Error>),
    /// The writer thread has stopped (session closed or abandoned during emergency restore).
    Stopped,
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(error) => write!(f, "failed to write to terminal: {error}"),
            Self::Stopped => f.write_str("terminal writer has stopped"),
        }
    }
}

impl std::error::Error for WriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Failed(error) => Some(error.as_ref()),
            Self::Stopped => None,
        }
    }
}

/// Error returned by [`Terminal::try_submit`](crate::Terminal::try_submit).
#[derive(Debug)]
#[non_exhaustive]
pub enum TrySubmitError {
    /// The output queue is full; the unsubmitted [`Batch`] is returned for retry.
    Full(Batch),
    /// Writing failed or the writer thread has stopped.
    Write(WriteError),
}

impl std::fmt::Display for TrySubmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Full(_) => f.write_str("terminal output queue is full"),
            Self::Write(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for TrySubmitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Full(_) => None,
            Self::Write(error) => Some(error),
        }
    }
}

/// How far the writer has got: the id of the last batch written in full.
#[derive(Debug, Default)]
struct Progress {
    written: Mutex<u64>,
    changed: Condvar,
}

impl Progress {
    fn record(&self, id: BatchId) {
        *self.written.lock().unwrap_or_else(PoisonError::into_inner) = id.0;
        self.changed.notify_all();
    }
}

/// The writer thread and its queue.
#[derive(Debug)]
pub(crate) struct Writer {
    queue: Option<SyncSender<(BatchId, Vec<u8>)>>,
    /// Written buffers on their way back from the writer thread.
    returned: Receiver<Vec<u8>>,
    /// Free buffers, in no order.
    pool: Vec<Vec<u8>>,
    /// The most free buffers kept: [`POOL_LEN`], and as many as were stocked.
    pool_len: usize,
    next_id: u64,
    control: Arc<WriterControl>,
    failure: Arc<Mutex<Option<Arc<io::Error>>>>,
    progress: Arc<Progress>,
    done: Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl Writer {
    /// Starts a writer thread that writes to `fd` and reports to `sink`.
    pub(crate) fn start<S: EventSink>(fd: OwnedFd, sink: S) -> io::Result<Self> {
        let (queue, jobs) = mpsc::sync_channel(QUEUE_LEN);
        let (recycle, returned) = mpsc::sync_channel(MAX_POOL_LEN);
        let (done_sender, done) = mpsc::channel();
        let control = Arc::new(WriterControl::default());
        let failure = Arc::new(Mutex::new(None));
        let progress = Arc::new(Progress::default());
        let thread = std::thread::Builder::new()
            .name("tgk-writer".into())
            .spawn({
                let control = Arc::clone(&control);
                let failure = Arc::clone(&failure);
                let progress = Arc::clone(&progress);
                move || {
                    let shared = Shared {
                        control: &control,
                        failure: &failure,
                        progress: &progress,
                    };
                    run(&fd, &jobs, &recycle, &shared, &sink);
                    let _ = done_sender.send(());
                }
            })?;
        Ok(Self {
            queue: Some(queue),
            returned,
            pool: Vec::with_capacity(MAX_POOL_LEN),
            pool_len: POOL_LEN,
            next_id: 1,
            control,
            failure,
            progress,
            done,
            thread: Some(thread),
        })
    }

    /// What the emergency restore needs to stop the writer.
    pub(crate) fn control(&self) -> Arc<WriterControl> {
        Arc::clone(&self.control)
    }

    /// An empty batch for about `len` bytes: the smallest free buffer that holds them, else the
    /// largest free one, else a new one.
    pub(crate) fn batch(&mut self, len: usize) -> Batch {
        self.take_returned();
        let fitting = self
            .pool
            .iter()
            .enumerate()
            .filter(|(_, bytes)| bytes.capacity() >= len)
            .min_by_key(|(_, bytes)| bytes.capacity());
        let chosen = fitting
            .or_else(|| {
                self.pool
                    .iter()
                    .enumerate()
                    .max_by_key(|(_, bytes)| bytes.capacity())
            })
            .map(|(index, _)| index);
        Batch {
            bytes: chosen.map_or_else(Vec::new, |index| self.pool.swap_remove(index)),
        }
    }

    /// Puts `batch`, unwritten, back among the free buffers.
    pub(crate) fn recycle(&mut self, batch: Batch) {
        let mut bytes = batch.bytes;
        bytes.clear();
        self.keep(bytes);
    }

    /// Pre-stocks the pool with `count + 1` buffers of at least `len` bytes (the extra buffer
    /// covers the last written batch while it is still returning from the writer thread).
    pub(crate) fn reserve(&mut self, count: usize, len: usize) {
        let count = count + 1;
        self.pool_len = self.pool_len.max((count + POOL_LEN).min(MAX_POOL_LEN));
        self.take_returned();
        let held = self
            .pool
            .iter()
            .filter(|bytes| bytes.capacity() >= len)
            .count();
        let mut missing = count.saturating_sub(held);
        self.pool
            .sort_unstable_by_key(|bytes| Reverse(bytes.capacity()));
        for bytes in &mut self.pool {
            if missing == 0 {
                break;
            }
            if bytes.capacity() < len {
                bytes.reserve_exact(len);
                missing -= 1;
            }
        }
        while missing > 0 && self.pool.len() < self.pool_len {
            self.pool.push(Vec::with_capacity(len));
            missing -= 1;
        }
    }

    /// Takes in the buffers the writer thread has written.
    fn take_returned(&mut self) {
        while let Ok(bytes) = self.returned.try_recv() {
            self.keep(bytes);
        }
    }

    /// Keeps the empty buffer `bytes` for reuse. A full pool keeps its largest buffers, which
    /// are the hardest to replace.
    fn keep(&mut self, bytes: Vec<u8>) {
        if self.pool.len() < self.pool_len {
            self.pool.push(bytes);
            return;
        }
        if let Some(smallest) = self.pool.iter_mut().min_by_key(|kept| kept.capacity())
            && smallest.capacity() < bytes.capacity()
        {
            *smallest = bytes;
        }
    }

    /// Queues `batch` for writing, waiting while the queue is full.
    pub(crate) fn submit(&mut self, batch: Batch) -> Result<BatchId, WriteError> {
        let queue = self.open_queue()?;
        let id = BatchId(self.next_id);
        queue.send((id, batch.bytes)).map_err(|_| self.stopped())?;
        self.next_id += 1;
        Ok(id)
    }

    /// Queues `batch` for writing unless the queue is full, in which case it comes back.
    pub(crate) fn try_submit(&mut self, batch: Batch) -> Result<BatchId, TrySubmitError> {
        let queue = self.open_queue().map_err(TrySubmitError::Write)?;
        let id = BatchId(self.next_id);
        match queue.try_send((id, batch.bytes)) {
            Ok(()) => {
                self.next_id += 1;
                Ok(id)
            }
            Err(TrySendError::Full((_, bytes))) => Err(TrySubmitError::Full(Batch { bytes })),
            Err(TrySendError::Disconnected(_)) => Err(TrySubmitError::Write(self.stopped())),
        }
    }

    /// The queue, unless the writer has failed or stopped.
    fn open_queue(&self) -> Result<&SyncSender<(BatchId, Vec<u8>)>, WriteError> {
        if let Some(error) = self.failure() {
            return Err(WriteError::Failed(error));
        }
        self.queue.as_ref().ok_or(WriteError::Stopped)
    }

    /// Why the writer takes no more: its failure, or else that it stopped.
    fn stopped(&self) -> WriteError {
        self.failure()
            .map_or(WriteError::Stopped, WriteError::Failed)
    }

    /// Waits up to `timeout` until every batch submitted so far has been written; returns
    /// whether they have.
    pub(crate) fn flush(&self, timeout: Duration) -> bool {
        let target = self.next_id - 1;
        let written = self
            .progress
            .written
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (written, _) = self
            .progress
            .changed
            .wait_timeout_while(written, timeout, |written| *written < target)
            .unwrap_or_else(PoisonError::into_inner);
        *written >= target
    }

    fn failure(&self) -> Option<Arc<io::Error>> {
        self.failure.lock().map_or_else(
            |poisoned| poisoned.into_inner().clone(),
            |failure| failure.clone(),
        )
    }

    /// Writes what is queued, then stops the thread; gives up waiting after `timeout`, leaving
    /// the thread to finish on its own. Returns whether the thread finished.
    pub(crate) fn finish(&mut self, timeout: Duration) -> bool {
        // Closing the queue ends the thread once it has written everything queued.
        self.queue = None;
        let finished = match self.done.recv_timeout(timeout) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => true,
            Err(RecvTimeoutError::Timeout) => false,
        };
        if finished && let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        finished
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.finish(Duration::ZERO);
    }
}

/// What the writer thread shares with the rest of the terminal.
struct Shared<'a> {
    control: &'a WriterControl,
    failure: &'a Mutex<Option<Arc<io::Error>>>,
    progress: &'a Progress,
}

fn run<S: EventSink>(
    fd: &OwnedFd,
    jobs: &Receiver<(BatchId, Vec<u8>)>,
    recycle: &SyncSender<Vec<u8>>,
    shared: &Shared<'_>,
    sink: &S,
) {
    let Shared {
        control,
        failure,
        progress,
    } = *shared;
    for (id, mut bytes) in jobs {
        if control.is_abandoned() {
            // Keep receiving, so submitters never block on a writer that writes nothing.
            continue;
        }
        match write_all(fd, &bytes, control) {
            Ok(true) => {
                progress.record(id);
                sink.send(TermEvent::Written(id));
                bytes.clear();
                // A full pool drops the buffer.
                let _ = recycle.try_send(bytes);
            }
            Ok(false) => {}
            Err(error) => {
                let error = Arc::new(error);
                if let Ok(mut slot) = failure.lock() {
                    *slot = Some(Arc::clone(&error));
                }
                sink.send(TermEvent::OutputFailed(error));
                return;
            }
        }
    }
}

/// Writes all of `bytes`, retrying after signals and waiting while the device is full.
/// Returns `Ok(false)` if the writer was abandoned part of the way.
fn write_all(fd: &OwnedFd, mut bytes: &[u8], control: &WriterControl) -> io::Result<bool> {
    while !bytes.is_empty() {
        if !control.begin_write() {
            return Ok(false);
        }
        let slice = &bytes[..bytes.len().min(WRITE_SLICE)];
        let result = rustix::io::write(fd, slice);
        control.end_write();
        match result {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(written) => bytes = &bytes[written..],
            Err(Errno::INTR) => {}
            // Someone made the device non-blocking: wait until it takes more.
            Err(Errno::AGAIN) => {
                let mut fds = [PollFd::new(fd, PollFlags::OUT)];
                let _ = poll(&mut fds, None);
            }
            Err(errno) => return Err(errno.into()),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    /// A writer into a pipe, the events it reports, and the pipe's read end.
    fn writer() -> (Writer, Receiver<TermEvent>, std::fs::File) {
        let (read, write) = rustix::pipe::pipe().unwrap();
        let (sink, events) = mpsc::channel();
        let writer = Writer::start(write, sink).unwrap();
        (writer, events, std::fs::File::from(read))
    }

    #[test]
    fn writes_batches_in_order_and_reports_them() {
        let (mut writer, events, mut pipe) = writer();
        let mut first = writer.batch(0);
        first.extend_from_slice(b"one,");
        let mut second = writer.batch(0);
        second.extend_from_slice(b"two");
        assert_eq!(writer.submit(first).unwrap().get(), 1);
        assert_eq!(writer.submit(second).unwrap().get(), 2);
        assert!(writer.finish(Duration::from_secs(5)));
        let mut written = String::new();
        pipe.read_to_string(&mut written).unwrap();
        assert_eq!(written, "one,two");
        let ids: Vec<u64> = events
            .try_iter()
            .map(|event| match event {
                TermEvent::Written(id) => id.get(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(ids, [1, 2]);
        assert!(matches!(
            writer.submit(Batch::new()),
            Err(WriteError::Stopped)
        ));
    }

    #[test]
    fn written_buffers_are_reused() {
        let (mut writer, events, _pipe) = writer();
        let mut batch = writer.batch(0);
        batch.reserve(1 << 16);
        let capacity = batch.capacity();
        batch.extend_from_slice(b"x");
        writer.submit(batch).unwrap();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)),
            Ok(TermEvent::Written(_))
        ));
        // The buffer comes back after the event, so wait for it briefly.
        let deadline = Instant::now() + Duration::from_secs(5);
        let reused = loop {
            let batch = writer.batch(0);
            if batch.capacity() > 0 || Instant::now() > deadline {
                break batch;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        assert!(reused.is_empty());
        assert_eq!(reused.capacity(), capacity);
    }

    #[test]
    fn free_buffers_are_handed_out_by_size() {
        let (mut writer, _events, _pipe) = writer();
        let buffers = [10, 100, 1000].map(Vec::with_capacity);
        let capacities = buffers.each_ref().map(Vec::capacity);
        for bytes in buffers {
            writer.recycle(Batch::from(bytes));
        }
        // The smallest that holds what is asked for, else the largest, else a new one.
        assert_eq!(writer.batch(50).capacity(), capacities[1]);
        assert_eq!(writer.batch(5000).capacity(), capacities[2]);
        assert_eq!(writer.batch(0).capacity(), capacities[0]);
        assert_eq!(writer.batch(0).capacity(), 0);
    }

    #[test]
    fn the_pool_is_stocked_before_buffers_are_needed() {
        let (mut writer, _events, _pipe) = writer();
        writer.recycle(Batch::from(Vec::with_capacity(10)));
        writer.recycle(Batch::from(Vec::with_capacity(5000)));
        // Two batches on their way, and the buffer the writer may hold: one buffer holds
        // enough already, one grows, and one is added.
        writer.reserve(2, 4096);
        let stocked: Vec<Batch> = (0..3).map(|_| writer.batch(4096)).collect();
        assert!(stocked.iter().all(|batch| batch.capacity() >= 4096));
        assert_eq!(writer.batch(0).capacity(), 0, "nothing else is free");

        // The pool keeps as many as are stocked, beyond its own eight.
        writer.reserve(19, 100);
        let stocked: Vec<Batch> = (0..20).map(|_| writer.batch(100)).collect();
        assert!(stocked.iter().all(|batch| batch.capacity() >= 100));
        for batch in stocked {
            writer.recycle(batch);
        }
        assert_eq!(writer.pool.len(), 20);
    }

    #[test]
    fn a_full_pool_keeps_its_largest_buffers() {
        let (mut writer, _events, _pipe) = writer();
        for _ in 0..POOL_LEN {
            writer.recycle(Batch::from(Vec::with_capacity(100)));
        }
        writer.recycle(Batch::from(Vec::with_capacity(1 << 20)));
        writer.recycle(Batch::from(Vec::with_capacity(1)));
        let capacities: Vec<usize> = (0..=POOL_LEN).map(|_| writer.batch(0).capacity()).collect();
        assert!(
            capacities[..POOL_LEN - 1]
                .iter()
                .all(|capacity| (100..1 << 20).contains(capacity)),
            "{capacities:?}"
        );
        assert!(capacities[POOL_LEN - 1] >= 1 << 20, "{capacities:?}");
        assert_eq!(capacities[POOL_LEN], 0, "{capacities:?}");
    }

    #[test]
    fn large_batches_are_written_whole() {
        let (mut writer, _events, mut pipe) = writer();
        let data: Vec<u8> = (0..1_000_000_u32).map(|n| n.to_le_bytes()[0]).collect();
        let reader = std::thread::spawn(move || {
            let mut all = Vec::new();
            pipe.read_to_end(&mut all).unwrap();
            all
        });
        writer.submit(Batch::from(data.clone())).unwrap();
        assert!(writer.finish(Duration::from_secs(10)));
        drop(writer);
        assert_eq!(reader.join().unwrap(), data);
    }

    #[test]
    fn full_queues_hand_batches_back() {
        // A pipe nobody reads fills up, and then the queue does.
        let (read, write) = rustix::pipe::pipe().unwrap();
        let (sink, _events) = mpsc::channel::<TermEvent>();
        let mut writer = Writer::start(write, sink).unwrap();
        let big = vec![b'x'; 1 << 20];
        let mut queued = 0;
        let returned = loop {
            match writer.try_submit(Batch::from(big.clone())) {
                Ok(id) => {
                    queued += 1;
                    assert_eq!(id.get(), queued);
                }
                Err(TrySubmitError::Full(batch)) => break batch,
                Err(other) => panic!("{other}"),
            }
            assert!(queued < 100, "the queue never filled");
        };
        assert_eq!(returned.len(), big.len(), "the batch comes back whole");
        assert!(
            !writer.flush(Duration::from_millis(20)),
            "nothing can be written"
        );
        // Reading frees the way.
        let reader = std::thread::spawn(move || {
            let mut pipe = std::fs::File::from(read);
            let mut sink = Vec::new();
            pipe.read_to_end(&mut sink).unwrap();
            sink.len()
        });
        assert!(writer.flush(Duration::from_secs(10)));
        let id = writer.try_submit(returned).unwrap();
        assert_eq!(id.get(), queued + 1);
        assert!(writer.finish(Duration::from_secs(10)));
        drop(writer);
        assert_eq!(
            reader.join().unwrap(),
            big.len() * usize::try_from(queued + 1).unwrap()
        );
    }

    #[test]
    fn flushing_with_nothing_submitted_returns_at_once() {
        let (writer, _events, _pipe) = writer();
        assert!(writer.flush(Duration::ZERO));
    }

    #[test]
    fn write_errors_are_reported_and_stop_the_writer() {
        let (read, write) = rustix::pipe::pipe().unwrap();
        drop(read);
        let (sink, events) = mpsc::channel();
        let mut writer = Writer::start(write, sink).unwrap();
        writer.submit(Batch::from(b"lost".to_vec())).unwrap();
        match events.recv_timeout(Duration::from_secs(5)) {
            Ok(TermEvent::OutputFailed(error)) => {
                assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            writer.submit(Batch::new()),
            Err(WriteError::Failed(_))
        ));
        assert!(matches!(
            writer.try_submit(Batch::new()),
            Err(TrySubmitError::Write(WriteError::Failed(_)))
        ));
    }

    #[test]
    fn abandoning_waits_for_a_write_in_progress_and_stops_the_next() {
        let control = WriterControl::default();
        assert!(control.begin_write());
        let started = Instant::now();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                control.end_write();
            });
            control.abandon(Duration::from_secs(5));
        });
        assert!(started.elapsed() >= Duration::from_millis(50));
        assert!(!control.begin_write());
        assert!(!control.busy.load(Ordering::SeqCst));
        // A write that cannot begin leaves nothing to wait for.
        let started = Instant::now();
        control.abandon(Duration::from_secs(5));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn an_abandoned_writer_writes_nothing_more() {
        let (mut writer, events, mut pipe) = writer();
        writer.control().abandon(Duration::from_secs(1));
        writer.submit(Batch::from(b"dropped".to_vec())).unwrap();
        assert!(writer.finish(Duration::from_secs(5)));
        drop(writer);
        let mut written = Vec::new();
        pipe.read_to_end(&mut written).unwrap();
        assert_eq!(written, b"");
        assert!(events.try_recv().is_err());
    }
}
