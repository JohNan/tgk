//! OS signal forwarding (`SIGWINCH`, `SIGCONT`, and termination signals) into [`TermEvent`]s.
//!
//! While a terminal session is open, termination signals (`SIGTERM`, `SIGHUP`, `SIGINT`, `SIGQUIT`)
//! are converted into [`TermEvent::Signal`] so the app can exit cleanly and restore the terminal.
//! A second termination signal — or one with no active receiver — triggers immediate emergency
//! restoration and re-raises the default signal handler. Once closed, default signal behavior is
//! restored automatically.

use std::io;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;

use signal_hook::consts::signal::{SIGCONT, SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGWINCH};
use signal_hook::iterator::{Handle, Signals};

use crate::event::{EventSink, Signal, TermEvent};
use crate::mode::ActiveModes;
use crate::restore;
use crate::tty::window_size;

const TERMINATION: [i32; 4] = [SIGTERM, SIGHUP, SIGINT, SIGQUIT];

/// When `true` (no active terminal session), termination signals invoke their OS default action.
static DEFAULT_ACTION: OnceLock<Result<Arc<AtomicBool>, io::ErrorKind>> = OnceLock::new();

fn default_action() -> io::Result<Arc<AtomicBool>> {
    DEFAULT_ACTION
        .get_or_init(|| {
            let flag = Arc::new(AtomicBool::new(true));
            for signal in TERMINATION {
                signal_hook::flag::register_conditional_default(signal, Arc::clone(&flag))
                    .map_err(|error| error.kind())?;
            }
            Ok(flag)
        })
        .clone()
        .map_err(io::Error::from)
}

#[derive(Debug)]
pub(crate) struct SignalThread {
    handle: Handle,
    thread: Option<JoinHandle<()>>,
    default_action: Arc<AtomicBool>,
}

impl SignalThread {
    pub(crate) fn start<S: EventSink>(
        sink: S,
        tty: OwnedFd,
        modes: Arc<ActiveModes>,
    ) -> io::Result<Self> {
        let default_action = default_action()?;
        let mut signals = Signals::new(TERMINATION.iter().copied().chain([SIGWINCH, SIGCONT]))?;
        let handle = signals.handle();
        let thread = std::thread::Builder::new()
            .name("tgk-signals".into())
            .spawn({
                let default_action = Arc::clone(&default_action);
                move || {
                    let mut terminations = 0;
                    for signal in signals.forever() {
                        match signal {
                            SIGWINCH => {
                                if !modes.in_band_resize.load(Ordering::SeqCst)
                                    && let Ok(size) = window_size(&tty)
                                {
                                    sink.send(TermEvent::Resize(size));
                                }
                            }
                            SIGCONT => {
                                sink.send(TermEvent::Signal(Signal::Continue));
                            }
                            signal => {
                                terminations += 1;
                                let delivered = terminations == 1
                                    && sink.send(TermEvent::Signal(
                                        Signal::from_number(signal).unwrap_or(Signal::Terminate),
                                    ));
                                if !delivered {
                                    restore::restore();
                                    default_action.store(true, Ordering::SeqCst);
                                    let _ = signal_hook::low_level::emulate_default_handler(signal);
                                }
                            }
                        }
                    }
                }
            })?;
        default_action.store(false, Ordering::SeqCst);
        Ok(Self {
            handle,
            thread: Some(thread),
            default_action,
        })
    }

    pub(crate) fn stop(&mut self) {
        self.default_action.store(true, Ordering::SeqCst);
        self.handle.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for SignalThread {
    fn drop(&mut self) {
        self.stop();
    }
}
