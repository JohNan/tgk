//! Background input thread: polls the tty, decodes input into [`TermEvent`]s, and drains
//! replies cleanly on close or suspend.
//!
//! Uses `poll` on the tty and a wake-up pipe, setting a timeout only while an ambiguous `ESC`
//! sequence is pending so an idle session consumes zero CPU. On close or suspend, it waits for a
//! trailing `DSR 5` reply (`CSI 0 n`) so no leftover terminal responses leak to the shell.

use std::io;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::thread::JoinHandle;
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, poll};
use rustix::io::Errno;
use tgk_protocol::reply::Reply;

use crate::event::{EventSink, TermEvent};
use crate::input::Decoder;
use crate::mode::ActiveModes;
use crate::tty::{pipe, timespec};

#[derive(Debug)]
pub(crate) struct Reader {
    closing: Arc<AtomicBool>,
    draining: Arc<AtomicBool>,
    drained: Receiver<()>,
    wake: Option<OwnedFd>,
    done: Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl Reader {
    pub(crate) fn start<S: EventSink>(
        tty: OwnedFd,
        pollable: bool,
        decoder: Decoder,
        pending: Vec<TermEvent>,
        escape_timeout: Duration,
        modes: Arc<ActiveModes>,
        sink: S,
    ) -> io::Result<Self> {
        let (wake_read, wake) = pipe()?;
        let (done_sender, done) = mpsc::channel();
        let (drained_sender, drained) = mpsc::sync_channel(1);
        let closing = Arc::new(AtomicBool::new(false));
        let draining = Arc::new(AtomicBool::new(false));
        let thread = std::thread::Builder::new()
            .name("tgk-input".into())
            .spawn({
                let closing = Arc::clone(&closing);
                let draining = Arc::clone(&draining);
                move || {
                    for event in pending {
                        sink.send(event);
                    }
                    let mut input = Input {
                        tty,
                        wake: wake_read,
                        pollable,
                        decoder,
                        escape_timeout,
                        closing,
                        draining,
                        drained: drained_sender,
                        modes,
                        sink,
                    };
                    input.run();
                    let _ = done_sender.send(());
                }
            })?;
        Ok(Self {
            closing,
            draining,
            drained,
            wake: Some(wake),
            done,
            thread: Some(thread),
        })
    }

    pub(crate) fn begin_drain(&self) {
        // Clear any stale notification from a previous timed-out drain.
        while self.drained.try_recv().is_ok() {}
        self.draining.store(true, Ordering::SeqCst);
    }

    pub(crate) fn end_drain(&self) {
        self.draining.store(false, Ordering::SeqCst);
    }

    pub(crate) fn wait_drained(&self, timeout: Duration) -> bool {
        let drained = self.drained.recv_timeout(timeout).is_ok();
        self.draining.store(false, Ordering::SeqCst);
        drained
    }

    pub(crate) fn begin_closing(&self) {
        self.closing.store(true, Ordering::SeqCst);
    }

    /// Waits up to `timeout` for the closing `DSR 5` reply, then closes the wake pipe to stop the
    /// thread. Non-pollable devices blocked in `read` are detached to exit with the process.
    pub(crate) fn finish(&mut self, timeout: Duration) -> bool {
        let drained = match self.done.recv_timeout(timeout) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => true,
            Err(RecvTimeoutError::Timeout) => false,
        };
        if !drained {
            // Closing the pipe's write end wakes a thread in `poll`.
            self.wake = None;
            if self.done.recv_timeout(Duration::from_millis(100)).is_err() {
                return false;
            }
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        drained
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.begin_closing();
            self.finish(Duration::ZERO);
        }
    }
}

/// The input thread's state.
struct Input<S> {
    tty: OwnedFd,
    wake: OwnedFd,
    pollable: bool,
    decoder: Decoder,
    escape_timeout: Duration,
    closing: Arc<AtomicBool>,
    draining: Arc<AtomicBool>,
    drained: SyncSender<()>,
    modes: Arc<ActiveModes>,
    sink: S,
}

impl<S: EventSink> Input<S> {
    fn run(&mut self) {
        let mut buf = vec![0; 16 * 1024];
        loop {
            if self.pollable {
                match self.wait() {
                    Wait::Input => {}
                    Wait::Woken => return,
                    Wait::Timeout => {
                        let sink = &self.sink;
                        self.decoder.flush_escape(|event| {
                            sink.send(event);
                        });
                        continue;
                    }
                }
            }
            match rustix::io::read(&self.tty, &mut buf) {
                Ok(0) => {
                    self.sink.send(TermEvent::InputEnded(None));
                    return;
                }
                Ok(count) => {
                    if self.deliver(&buf[..count]) {
                        return;
                    }
                }
                Err(Errno::INTR | Errno::AGAIN) => {}
                Err(errno) => {
                    self.sink
                        .send(TermEvent::InputEnded(Some(Arc::new(errno.into()))));
                    return;
                }
            }
        }
    }

    /// Waits for input, the wake-up pipe, or the escape timeout.
    fn wait(&self) -> Wait {
        let timeout = self
            .decoder
            .has_pending_escape()
            .then(|| timespec(self.escape_timeout));
        loop {
            let mut fds = [
                PollFd::new(&self.tty, PollFlags::IN),
                PollFd::new(&self.wake, PollFlags::IN),
            ];
            match poll(&mut fds, timeout.as_ref()) {
                Ok(0) => return Wait::Timeout,
                Ok(_) if !fds[1].revents().is_empty() => return Wait::Woken,
                Err(Errno::INTR) => {}
                // On an error, reading reports what is wrong.
                Ok(_) | Err(_) => return Wait::Input,
            }
        }
    }

    /// Decodes and delivers `bytes`; returns true when the closing reply has arrived.
    fn deliver(&mut self, bytes: &[u8]) -> bool {
        let closing = self.closing.load(Ordering::SeqCst);
        self.decoder
            .set_pixel_mouse(self.modes.pixel_mouse.load(Ordering::SeqCst));
        // An answer comes after its query, which is counted before it is sent.
        self.decoder
            .await_cursor_reports(self.modes.cursor_reports.swap(0, Ordering::SeqCst));
        let mut drained = false;
        let (sink, draining, drained_sender) = (&self.sink, &self.draining, &self.drained);
        self.decoder.feed(bytes, |event| {
            if drained {
                // Anything after the closing reply belongs to whoever reads the terminal next;
                // it is lost here, which only happens if keys are typed during the last
                // round trip.
                return;
            }
            let status = matches!(event, TermEvent::Reply(Reply::OperatingStatus(_)));
            if closing && status {
                drained = true;
            } else if status && draining.swap(false, Ordering::SeqCst) {
                let _ = drained_sender.try_send(());
            } else {
                sink.send(event);
            }
        });
        drained
    }
}

/// Why [`Input::wait`] returned.
enum Wait {
    Input,
    Woken,
    Timeout,
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsFd;
    use std::time::Instant;

    use super::*;
    use tgk_core::Key;

    fn start(pollable: bool) -> (Reader, OwnedFd, Receiver<TermEvent>) {
        let (reader, write, events, _) = start_with_modes(pollable);
        (reader, write, events)
    }

    fn start_with_modes(
        pollable: bool,
    ) -> (Reader, OwnedFd, Receiver<TermEvent>, Arc<ActiveModes>) {
        let (read, write) = rustix::pipe::pipe().unwrap();
        let (sink, events) = mpsc::channel();
        let pending = vec![TermEvent::Focus(true)];
        let modes = Arc::new(ActiveModes::default());
        let reader = Reader::start(
            read,
            pollable,
            Decoder::new(),
            pending,
            Duration::from_millis(20),
            Arc::clone(&modes),
            sink,
        )
        .unwrap();
        (reader, write, events, modes)
    }

    fn next(events: &Receiver<TermEvent>) -> TermEvent {
        events
            .recv_timeout(Duration::from_secs(5))
            .expect("an event")
    }

    #[test]
    fn delivers_pending_events_then_input() {
        let (mut reader, input, events) = start(true);
        assert!(matches!(next(&events), TermEvent::Focus(true)));
        rustix::io::write(&input, b"a").unwrap();
        assert!(matches!(next(&events), TermEvent::Key(key) if key.key == Key::Char('a')));
        reader.begin_closing();
        rustix::io::write(&input, b"\x1b[0n").unwrap();
        assert!(reader.finish(Duration::from_secs(5)));
    }

    #[test]
    fn a_lone_escape_becomes_a_key_after_the_timeout() {
        let (_reader, input, events) = start(true);
        let _ = next(&events);
        let started = Instant::now();
        rustix::io::write(&input, b"\x1b").unwrap();
        assert!(matches!(next(&events), TermEvent::Key(key) if key.key == Key::Escape));
        assert!(started.elapsed() >= Duration::from_millis(20));
    }

    #[test]
    fn closing_drains_replies_up_to_the_operating_status() {
        let (mut reader, input, events) = start(true);
        let _ = next(&events);
        reader.begin_closing();
        rustix::io::write(&input, b"\x1b[?62;22c\x1b[0nx").unwrap();
        assert!(reader.finish(Duration::from_secs(5)));
        let rest: Vec<TermEvent> = events.try_iter().collect();
        assert!(
            matches!(&rest[..], [TermEvent::Reply(Reply::DeviceAttributes(_))]),
            "{rest:?}"
        );
    }

    #[test]
    fn draining_swallows_one_status_reply_and_keeps_reading() {
        let (mut reader, input, events) = start(true);
        let _ = next(&events);
        reader.begin_drain();
        rustix::io::write(&input, b"\x1b[?62;22c\x1b[0n").unwrap();
        assert!(reader.wait_drained(Duration::from_secs(5)));
        assert!(matches!(
            next(&events),
            TermEvent::Reply(Reply::DeviceAttributes(_))
        ));
        // After the drain, status replies and input are delivered as usual.
        rustix::io::write(&input, b"\x1b[0nb").unwrap();
        assert!(matches!(
            next(&events),
            TermEvent::Reply(Reply::OperatingStatus(true))
        ));
        assert!(matches!(next(&events), TermEvent::Key(key) if key.key == Key::Char('b')));
        // A drain whose reply never comes gives up.
        reader.begin_drain();
        assert!(!reader.wait_drained(Duration::from_millis(20)));
        reader.begin_closing();
        rustix::io::write(&input, b"\x1b[0n").unwrap();
        assert!(reader.finish(Duration::from_secs(5)));
    }

    #[test]
    fn closing_without_a_reply_wakes_the_thread() {
        let (mut reader, _input, events) = start(true);
        let _ = next(&events);
        reader.begin_closing();
        assert!(!reader.finish(Duration::from_millis(50)));
        assert!(reader.thread.is_none(), "the thread was joined");
    }

    #[test]
    fn end_of_input_is_reported() {
        let (mut reader, input, events) = start(false);
        let _ = next(&events);
        drop(input);
        assert!(matches!(next(&events), TermEvent::InputEnded(None)));
        assert!(reader.finish(Duration::from_secs(5)));
    }

    #[test]
    fn pixel_mouse_follows_the_shared_flag() {
        let (_reader, input, events, modes) = start_with_modes(true);
        let _ = next(&events);
        modes.pixel_mouse.store(true, Ordering::SeqCst);
        rustix::io::write(input.as_fd(), b"\x1b[<35;-2;7M").unwrap();
        assert!(matches!(
            next(&events),
            TermEvent::Mouse(mouse) if mouse.position == crate::mouse::MousePosition::Pixel { x: -2, y: 7 }
        ));
    }

    #[test]
    fn plain_cursor_reports_are_read_as_many_times_as_asked() {
        let (_reader, input, events, modes) = start_with_modes(true);
        let _ = next(&events);
        modes.cursor_reports.store(1, Ordering::SeqCst);
        rustix::io::write(input.as_fd(), b"\x1b[3;1R\x1b[1;2R").unwrap();
        assert!(matches!(
            next(&events),
            TermEvent::Reply(Reply::CursorPosition {
                row: 2,
                col: 0,
                extended: false,
            })
        ));
        // The count went to the decoder, and is used up: Shift+F3 is a key.
        assert_eq!(modes.cursor_reports.load(Ordering::SeqCst), 0);
        assert!(matches!(next(&events), TermEvent::Key(_)));
    }
}
