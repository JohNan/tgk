//! Application-driven pixel renderer (`PixelSource` and `PixelSender`).

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tgk_core::{
    Activity, EventSink, FrameHandle, InputEvent, Renderer, RendererError, RendererEvent, Viewport,
};

/// A [`Renderer`] backed by frames pushed directly from your application.
///
/// Construct a `(PixelSource, PixelSender)` pair with [`PixelSource::new`], hand the
/// `PixelSource` to [`App::add_surface`](crate::App::add_surface), and push frames from any
/// thread using the [`PixelSender`]. Ideal for games, plots, video players, or custom drawing
/// loops.
#[derive(Debug)]
pub struct PixelSource {
    shared: Arc<Shared>,
}

/// Thread-safe handle for pushing frames into a [`PixelSource`].
///
/// Clones send to the same underlying surface.
#[derive(Debug, Clone)]
pub struct PixelSender {
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    sink: Option<EventSink>,
    viewport: Option<Viewport>,
    stopped: bool,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl fmt::Debug for Shared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state();
        f.debug_struct("Shared")
            .field("started", &state.sink.is_some())
            .field("viewport", &state.viewport)
            .field("stopped", &state.stopped)
            .finish()
    }
}

/// Error returned by [`PixelSender::send`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SendError {
    /// The `PixelSource` has not been started on a surface yet.
    NotStarted,
    /// The surface has closed and is no longer accepting frames.
    Stopped,
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotStarted => "pixel source has not been started",
            Self::Stopped => "pixel source has stopped",
        })
    }
}

impl std::error::Error for SendError {}

impl PixelSource {
    /// Creates a new `(PixelSource, PixelSender)` pair.
    #[must_use]
    pub fn new() -> (Self, PixelSender) {
        let shared = Arc::new(Shared::default());
        (
            Self {
                shared: Arc::clone(&shared),
            },
            PixelSender { shared },
        )
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.shared.state()
    }
}

impl PixelSender {
    /// Submits `frame` as the next frame for the surface.
    ///
    /// Frames should match the current [`PixelSender::viewport`] size; mismatched sizes display
    /// over their overlapping region.
    ///
    /// # Errors
    ///
    /// Returns [`SendError::NotStarted`] before the surface starts or [`SendError::Stopped`]
    /// after it stops. On error, `frame` is dropped.
    pub fn send(&self, frame: FrameHandle) -> Result<(), SendError> {
        let sink = {
            let state = self.shared.state();
            if state.stopped {
                return Err(SendError::Stopped);
            }
            state.sink.clone().ok_or(SendError::NotStarted)?
        };
        // Send outside the mutex so channel backpressure does not block viewport updates.
        if sink.send(RendererEvent::Frame(frame)) {
            Ok(())
        } else {
            Err(SendError::Stopped)
        }
    }

    /// Returns the surface's current [`Viewport`], or `None` before the surface starts.
    #[must_use]
    pub fn viewport(&self) -> Option<Viewport> {
        self.shared.state().viewport
    }
}

impl Renderer for PixelSource {
    fn start(&mut self, viewport: Viewport, sink: EventSink) -> Result<(), RendererError> {
        let mut state = self.state();
        state.sink = Some(sink);
        state.viewport = Some(viewport);
        state.stopped = false;
        Ok(())
    }

    fn set_viewport(&mut self, viewport: Viewport) -> Result<(), RendererError> {
        self.state().viewport = Some(viewport);
        Ok(())
    }

    fn input(&mut self, _event: InputEvent) -> Result<(), RendererError> {
        Ok(())
    }

    fn set_activity(&mut self, _activity: Activity) -> Result<(), RendererError> {
        Ok(())
    }

    fn request_full_frame(&mut self) -> Result<(), RendererError> {
        // The presenter retains the last frame in its shadow buffer for redraws.
        Ok(())
    }

    fn stop(&mut self) -> Result<(), RendererError> {
        let sink = {
            let mut state = self.state();
            state.stopped = true;
            state.sink.take()
        };
        if let Some(sink) = sink {
            let _ = sink.send(RendererEvent::Closed);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use tgk_core::{AlphaMode, FrameBuffer, PixelFormat, PixelSize};

    use super::*;

    fn frame() -> FrameHandle {
        FrameHandle::owned(FrameBuffer::new(
            PixelSize::new(2, 2),
            PixelFormat::Bgra8,
            AlphaMode::Premultiplied,
        ))
    }

    #[test]
    fn frames_flow_while_started() {
        let (mut source, sender) = PixelSource::new();
        assert_eq!(sender.send(frame()), Err(SendError::NotStarted));
        assert_eq!(sender.viewport(), None);
        let (events, received) = mpsc::sync_channel(4);
        let sink = EventSink::new(move |event| events.send(event).is_ok());
        let viewport = Viewport::new(PixelSize::new(2, 2));
        source.start(viewport, sink).unwrap();
        assert_eq!(sender.viewport(), Some(viewport));
        sender.clone().send(frame()).unwrap();
        assert!(matches!(received.try_recv(), Ok(RendererEvent::Frame(_))));
        source
            .set_viewport(Viewport::new(PixelSize::new(4, 4)))
            .unwrap();
        assert_eq!(
            sender.viewport().map(|viewport| viewport.size),
            Some(PixelSize::new(4, 4))
        );
        source.stop().unwrap();
        assert!(matches!(received.try_recv(), Ok(RendererEvent::Closed)));
        assert_eq!(sender.send(frame()), Err(SendError::Stopped));
        source.stop().unwrap();
    }
}
