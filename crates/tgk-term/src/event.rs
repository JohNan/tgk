//! Terminal events and the [`EventSink`] trait used to deliver them.

use std::fmt;
use std::io;
use std::sync::Arc;
use std::sync::mpsc::{Sender, SyncSender};

use tgk_core::{ColorScheme, KeyEvent};
use tgk_protocol::reply::Reply;

use crate::mouse::MouseEvent;
use crate::tty::WindowSize;

/// An event produced by the terminal session.
///
/// The input thread emits keys, mouse events, pastes, focus, visibility, in-band resizes, color
/// scheme changes, and replies; the writer thread emits [`TermEvent::Written`] and
/// [`TermEvent::OutputFailed`]; the signal thread emits [`TermEvent::Signal`] and `SIGWINCH`-based
/// [`TermEvent::Resize`] events when in-band resize reporting is off.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum TermEvent {
    /// Key press, repeat, or release event.
    Key(KeyEvent),
    /// Mouse button, motion, or scroll event.
    Mouse(MouseEvent),
    /// Pasted text received via bracketed paste.
    Paste(String),
    /// Terminal focus gained (`true`) or lost (`false`).
    Focus(bool),
    /// Terminal window became visible (`true`) or hidden (`false`).
    Visible(bool),
    /// Terminal window resized.
    Resize(WindowSize),
    /// Terminal light/dark color scheme reported or changed.
    ColorScheme(ColorScheme),
    /// Parsed terminal reply to a query.
    Reply(Reply),
    /// OS signal received while the terminal session is open.
    Signal(Signal),
    /// Submitted output batch finished writing to the tty.
    Written(BatchId),
    /// Terminal input reached EOF (`None`) or failed with an I/O error.
    InputEnded(Option<Arc<io::Error>>),
    /// Writing to the terminal failed; subsequent writes will also fail.
    OutputFailed(Arc<io::Error>),
}

/// OS signals forwarded as [`TermEvent::Signal`] while a terminal session is open.
///
/// Termination signals are delivered as events so the application can shut down cleanly and restore
/// the terminal. A second termination signal restores the terminal immediately and terminates the
/// process using the default handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Signal {
    /// `SIGTERM`: termination request.
    Terminate,
    /// `SIGHUP`: controlling terminal hung up.
    Hangup,
    /// `SIGINT`: interrupt signal (sent externally via `kill`; Ctrl-C is a normal key in raw mode).
    Interrupt,
    /// `SIGQUIT`: quit signal.
    Quit,
    /// `SIGCONT`: process resumed after suspension.
    Continue,
}

impl Signal {
    /// Returns the OS signal number.
    #[must_use]
    pub fn number(self) -> i32 {
        use signal_hook::consts::signal::{SIGCONT, SIGHUP, SIGINT, SIGQUIT, SIGTERM};
        match self {
            Self::Terminate => SIGTERM,
            Self::Hangup => SIGHUP,
            Self::Interrupt => SIGINT,
            Self::Quit => SIGQUIT,
            Self::Continue => SIGCONT,
        }
    }

    /// Maps an OS signal number to a [`Signal`], returning `None` if unhandled.
    #[must_use]
    pub fn from_number(number: i32) -> Option<Self> {
        [
            Self::Terminate,
            Self::Hangup,
            Self::Interrupt,
            Self::Quit,
            Self::Continue,
        ]
        .into_iter()
        .find(|signal| signal.number() == number)
    }

    /// Returns `true` if this signal requests process termination.
    #[must_use]
    pub fn is_termination(self) -> bool {
        !matches!(self, Self::Continue)
    }
}

impl fmt::Display for Signal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Terminate => "SIGTERM",
            Self::Hangup => "SIGHUP",
            Self::Interrupt => "SIGINT",
            Self::Quit => "SIGQUIT",
            Self::Continue => "SIGCONT",
        })
    }
}

/// Monotonically increasing identifier for a submitted output [`Batch`](crate::Batch).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BatchId(pub(crate) u64);

impl BatchId {
    /// Returns the 1-based sequence number of this batch.
    #[must_use]
    pub fn get(self) -> u64 {
        self.0
    }
}

/// Destination for [`TermEvent`]s emitted by the terminal's background threads.
///
/// Implemented automatically for [`Sender`] and [`SyncSender`] whenever `T: From<TermEvent>`,
/// allowing callers to wrap terminal events inside their application's event enum.
pub trait EventSink: Clone + Send + 'static {
    /// Sends `event` to the consumer, returning `false` if the receiver has been dropped.
    fn send(&self, event: TermEvent) -> bool;
}

impl<T: From<TermEvent> + Send + 'static> EventSink for Sender<T> {
    fn send(&self, event: TermEvent) -> bool {
        Sender::send(self, event.into()).is_ok()
    }
}

impl<T: From<TermEvent> + Send + 'static> EventSink for SyncSender<T> {
    fn send(&self, event: TermEvent) -> bool {
        SyncSender::send(self, event.into()).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn signals_round_trip_through_their_numbers() {
        for signal in [
            Signal::Terminate,
            Signal::Hangup,
            Signal::Interrupt,
            Signal::Quit,
            Signal::Continue,
        ] {
            assert_eq!(Signal::from_number(signal.number()), Some(signal));
        }
        assert_eq!(Signal::from_number(signal_hook::consts::SIGWINCH), None);
    }

    #[derive(Debug)]
    enum AppEvent {
        Terminal(TermEvent),
    }

    impl From<TermEvent> for AppEvent {
        fn from(event: TermEvent) -> Self {
            Self::Terminal(event)
        }
    }

    #[test]
    fn senders_of_any_convertible_type_are_sinks() {
        let (sender, receiver) = mpsc::channel::<AppEvent>();
        assert!(EventSink::send(&sender, TermEvent::Focus(true)));
        assert!(matches!(
            receiver.recv(),
            Ok(AppEvent::Terminal(TermEvent::Focus(true)))
        ));
        drop(receiver);
        assert!(!EventSink::send(&sender, TermEvent::Focus(false)));

        let (sender, receiver) = mpsc::sync_channel::<TermEvent>(1);
        assert!(EventSink::send(&sender, TermEvent::Visible(true)));
        assert!(matches!(receiver.recv(), Ok(TermEvent::Visible(true))));
    }

    #[test]
    fn signals() {
        assert_eq!(Signal::Terminate.number(), signal_hook::consts::SIGTERM);
        assert_eq!(Signal::Hangup.to_string(), "SIGHUP");
        assert!(Signal::Quit.is_termination());
        assert!(!Signal::Continue.is_termination());
    }
}
