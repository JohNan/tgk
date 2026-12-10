//! Renderer trait, viewport configuration, and renderer-to-engine events.
//!
//! Renderers are push-based. The engine starts a renderer with a [`Viewport`] and an
//! [`EventSink`], and the renderer pushes frames and events into the sink from any thread as
//! they become ready. In return, the engine notifies the renderer of viewport changes, forwards
//! input events, and reports surface activity so the renderer can throttle or pause when hidden.

use std::fmt;
use std::io;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};

use crate::color::{ColorScheme, Rgba8};
use crate::frame::FrameHandle;
use crate::geometry::PixelSize;
use crate::input::InputEvent;
use crate::json::Json;
use crate::ui::{Command, Dialog, Menu, PointerShape};

/// A frame producer for a terminal surface (such as a web engine, image decoder, or custom
/// pixel buffer).
///
/// This trait is object-safe (`Box<dyn Renderer>`). Renderer-specific controls, such as web
/// navigation or JavaScript evaluation, live on the concrete renderer type.
pub trait Renderer: Send {
    /// Starts producing frames for `viewport`, delivering frames and events to `sink`.
    ///
    /// # Errors
    ///
    /// Returns [`RendererError`] if startup fails (for example, spawning a thread or subprocess).
    fn start(&mut self, viewport: Viewport, sink: EventSink) -> Result<(), RendererError>;

    /// Updates the target viewport (dimensions, DPI scale, color scheme, background, or FPS cap).
    ///
    /// Subsequent frames should match the new viewport, beginning with a full-damage frame.
    ///
    /// # Errors
    ///
    /// Returns [`RendererError`] if the renderer is not running or cannot apply the new viewport.
    fn set_viewport(&mut self, viewport: Viewport) -> Result<(), RendererError>;

    /// Delivers a user input event with pointer coordinates in viewport device pixels.
    ///
    /// # Errors
    ///
    /// Returns [`RendererError::NotRunning`] if stopped, or [`RendererError::Unsupported`] if
    /// the renderer does not accept this input.
    fn input(&mut self, event: InputEvent) -> Result<(), RendererError>;

    /// Updates surface visibility/focus so the renderer can throttle or pause work when hidden.
    ///
    /// # Errors
    ///
    /// Returns [`RendererError::NotRunning`] if the renderer is stopped.
    fn set_activity(&mut self, activity: Activity) -> Result<(), RendererError>;

    /// Requests an immediate full-damage frame (for instance, after the terminal discards its
    /// graphics state).
    ///
    /// # Errors
    ///
    /// Returns [`RendererError::NotRunning`] if the renderer is stopped.
    fn request_full_frame(&mut self) -> Result<(), RendererError>;

    /// Handles a UI command from the engine, such as answering a dialog/menu or querying the
    /// current text selection.
    ///
    /// Renderers that do not emit UI requests can rely on the default implementation, which
    /// returns [`RendererError::Unsupported`].
    ///
    /// # Errors
    ///
    /// Returns [`RendererError::Unsupported`] by default, or [`RendererError::NotRunning`] if
    /// the renderer has stopped.
    fn command(&mut self, command: Command) -> Result<(), RendererError> {
        Err(RendererError::Unsupported {
            operation: command.subject(),
        })
    }

    /// Stops frame production and releases resources. Calling `stop` on an already-stopped
    /// renderer is a no-op.
    ///
    /// # Errors
    ///
    /// Returns [`RendererError`] if cleanup fails; the renderer is still considered stopped.
    fn stop(&mut self) -> Result<(), RendererError>;
}

/// Target surface dimensions, color settings, and frame pacing for a [`Renderer`].
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct Viewport {
    /// Surface dimensions in device pixels (grid cells multiplied by cell size).
    pub size: PixelSize,
    /// Device pixels per CSS pixel (used by web renderers).
    pub device_pixel_ratio: f32,
    /// Preferred light or dark color scheme.
    pub color_scheme: ColorScheme,
    /// Terminal background color, for content that blends with the terminal.
    pub background: Rgba8,
    /// Maximum frame rate the presentation engine will display.
    pub max_fps: f32,
}

impl Viewport {
    /// Creates a viewport of `size` device pixels with 1× DPR, dark color scheme, black
    /// background, and a 60 FPS cap.
    #[must_use]
    pub fn new(size: PixelSize) -> Self {
        Self {
            size,
            device_pixel_ratio: 1.0,
            color_scheme: ColorScheme::Dark,
            background: Rgba8::BLACK,
            max_fps: 60.0,
        }
    }

    /// Sets the device pixel ratio.
    #[must_use]
    pub fn with_device_pixel_ratio(mut self, ratio: f32) -> Self {
        self.device_pixel_ratio = ratio;
        self
    }

    /// Sets the preferred color scheme and terminal background color.
    #[must_use]
    pub fn with_colors(mut self, scheme: ColorScheme, background: Rgba8) -> Self {
        self.color_scheme = scheme;
        self.background = background;
        self
    }

    /// Sets the maximum target frames per second.
    #[must_use]
    pub fn with_max_fps(mut self, fps: f32) -> Self {
        self.max_fps = fps;
        self
    }
}

/// Focus and visibility state of a rendered surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Activity {
    /// Surface is visible and the terminal has keyboard focus.
    Focused,
    /// Surface is visible, but the terminal is unfocused.
    Visible,
    /// Surface is hidden or off-screen.
    Hidden,
}

/// Events emitted by a [`Renderer`] to the engine through its [`EventSink`].
#[derive(Debug)]
#[non_exhaustive]
pub enum RendererEvent {
    /// A newly rendered frame and its damage relative to the previous frame.
    Frame(FrameHandle),
    /// Initial content has finished loading.
    Ready,
    /// Content has settled (animations complete and ready for a deterministic snapshot).
    Rendered,
    /// Content started (`true`) or finished/stopped (`false`) loading.
    Loading(bool),
    /// Document or content title changed.
    Title(String),
    /// Current content URL changed.
    Url(String),
    /// Back/forward navigation availability changed.
    History {
        /// Whether navigating back is possible.
        back: bool,
        /// Whether navigating forward is possible.
        forward: bool,
    },
    /// Arbitrary JSON message sent from content (for example, via a web page bridge).
    Message(Json),
    /// Response to an application request (such as script evaluation), identified by `request`.
    Reply {
        /// Request ID to correlate with the caller.
        request: u64,
        /// Result value or error description.
        result: Result<Json, String>,
    },
    /// Freshly painted snapshot answering an application snapshot request.
    ///
    /// Unlike normal frames, a snapshot reflects the content state at the moment requested.
    /// `picture` is `None` if painting failed.
    Snapshot {
        /// Request ID to correlate with the caller.
        request: u64,
        /// Painted frame, or `None` if unavailable.
        picture: Option<FrameHandle>,
    },
    /// Log entry written to the content's console.
    Console(ConsoleEntry),
    /// Requested mouse cursor shape while hovering over the content.
    PointerShape(PointerShape),
    /// Tooltip text to display while hovering, or `None` to hide it.
    Tooltip(Option<String>),
    /// Destination URL of the hovered link, or `None` when no link is hovered.
    Link(Option<String>),
    /// Modal dialog (`alert`, `confirm`, or `prompt`) awaiting [`Command::CloseDialog`].
    Dialog(Dialog),
    /// Popup menu (such as an HTML `<select>`) awaiting [`Command::CloseMenu`].
    Menu(Menu),
    /// Currently selected text (possibly empty), returned in response to
    /// [`Command::ReportSelection`].
    Selection(String),
    /// Text copied to the clipboard by the content.
    Clipboard(String),
    /// Non-error informational message for the user (e.g. a form validation notice).
    Notice(String),
    /// Recoverable or diagnostic error from the renderer.
    Error(RendererError),
    /// Renderer has shut down and will emit no further events.
    Closed,
}

/// A message logged to the content's console (e.g. `console.log` or an uncaught exception).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConsoleEntry {
    /// Severity level.
    pub level: ConsoleLevel,
    /// Logged message text.
    pub text: String,
}

/// Severity level of a [`ConsoleEntry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum ConsoleLevel {
    /// Verbose debugging output.
    Debug,
    /// General informational message.
    Info,
    /// Non-fatal warning.
    Warning,
    /// Error or uncaught exception.
    Error,
}

impl fmt::Display for ConsoleLevel {
    /// Formats as `"debug"`, `"info"`, `"warning"`, or `"error"`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        })
    }
}

/// Thread-safe handle for delivering [`RendererEvent`]s from a renderer to the engine.
///
/// The engine supplies an `EventSink` in [`Renderer::start`]. Clones forward to the same
/// destination, and [`EventSink::send`] performs no allocations.
#[derive(Clone)]
pub struct EventSink {
    deliver: Arc<dyn Fn(RendererEvent) -> bool + Send + Sync>,
}

impl EventSink {
    /// Creates a sink backed by `deliver`, which should return `false` once the receiver has
    /// disconnected.
    pub fn new(deliver: impl Fn(RendererEvent) -> bool + Send + Sync + 'static) -> Self {
        Self {
            deliver: Arc::new(deliver),
        }
    }

    /// Creates a bounded channel-backed sink and its matching [`Receiver`].
    ///
    /// Useful when driving a renderer directly without the full `App` loop.
    #[must_use]
    pub fn channel(bound: usize) -> (Self, Receiver<RendererEvent>) {
        let (sender, events) = mpsc::sync_channel(bound);
        (Self::new(move |event| sender.send(event).is_ok()), events)
    }

    /// Sends `event` to the engine.
    ///
    /// Returns `false` if the receiver has disconnected, signaling that the renderer should stop.
    #[must_use = "a renderer should stop once nobody receives its events"]
    pub fn send(&self, event: RendererEvent) -> bool {
        (self.deliver)(event)
    }
}

impl fmt::Debug for EventSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventSink").finish_non_exhaustive()
    }
}

/// Error returned by a [`Renderer`] operation.
#[derive(Debug)]
#[non_exhaustive]
pub enum RendererError {
    /// The renderer has not been started or has already stopped.
    NotRunning,
    /// The renderer does not support the requested operation.
    Unsupported {
        /// Human-readable description of the unsupported operation.
        operation: &'static str,
    },
    /// An underlying OS or I/O operation failed.
    Io {
        /// Short description of the action that failed (e.g. `"spawn worker thread"`).
        action: &'static str,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// Renderer-specific failure wrapping the underlying error.
    Failed(Box<dyn std::error::Error + Send + Sync>),
}

impl fmt::Display for RendererError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning => f.write_str("renderer is not running"),
            Self::Unsupported { operation } => {
                write!(f, "renderer does not support {operation}")
            }
            Self::Io { action, source } => write!(f, "failed to {action}: {source}"),
            Self::Failed(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for RendererError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Failed(error) => Some(error.as_ref()),
            Self::NotRunning | Self::Unsupported { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::frame::FrameBuffer;
    use crate::pixel::{AlphaMode, PixelFormat};

    /// A renderer that sends one frame when started, for the trait's object safety.
    struct OneFrame {
        sink: Option<EventSink>,
    }

    impl Renderer for OneFrame {
        fn start(&mut self, viewport: Viewport, sink: EventSink) -> Result<(), RendererError> {
            let buffer = FrameBuffer::new(viewport.size, PixelFormat::Bgra8, AlphaMode::Straight);
            if sink.send(RendererEvent::Frame(FrameHandle::owned(buffer))) {
                self.sink = Some(sink);
            }
            Ok(())
        }

        fn set_viewport(&mut self, _: Viewport) -> Result<(), RendererError> {
            Ok(())
        }

        fn input(&mut self, _: InputEvent) -> Result<(), RendererError> {
            Err(RendererError::Unsupported { operation: "input" })
        }

        fn set_activity(&mut self, _: Activity) -> Result<(), RendererError> {
            Ok(())
        }

        fn request_full_frame(&mut self) -> Result<(), RendererError> {
            Ok(())
        }

        fn stop(&mut self) -> Result<(), RendererError> {
            if let Some(sink) = self.sink.take() {
                // Nobody may be listening any more; the renderer stops either way.
                let _ = sink.send(RendererEvent::Closed);
            }
            Ok(())
        }
    }

    #[test]
    fn renderers_deliver_through_their_sink() {
        let (sender, events) = mpsc::sync_channel(4);
        let sink = EventSink::new(move |event| sender.send(("surface 1", event)).is_ok());
        let mut renderer: Box<dyn Renderer> = Box::new(OneFrame { sink: None });
        let viewport = Viewport::new(PixelSize::new(4, 2)).with_max_fps(30.0);
        renderer.start(viewport, sink.clone()).unwrap();
        renderer.stop().unwrap();
        renderer.stop().unwrap();
        let received: Vec<_> = events.try_iter().collect();
        assert!(matches!(
            &received[..],
            [
                ("surface 1", RendererEvent::Frame(frame)),
                ("surface 1", RendererEvent::Closed)
            ] if frame.size() == PixelSize::new(4, 2)
        ));
        drop(events);
        assert!(!sink.send(RendererEvent::Ready), "nobody receives");
        assert_eq!(
            renderer
                .input(InputEvent::Focus(true))
                .unwrap_err()
                .to_string(),
            "renderer does not support input"
        );
        assert_eq!(
            renderer
                .command(Command::ReportSelection)
                .unwrap_err()
                .to_string(),
            "renderer does not support selections"
        );
    }

    #[test]
    fn viewports_have_defaults_and_setters() {
        let viewport = Viewport::new(PixelSize::new(1600, 1000))
            .with_device_pixel_ratio(2.0)
            .with_colors(ColorScheme::Light, Rgba8::WHITE);
        assert_eq!(viewport.size, PixelSize::new(1600, 1000));
        assert!((viewport.device_pixel_ratio - 2.0).abs() < f32::EPSILON);
        assert_eq!(viewport.color_scheme, ColorScheme::Light);
        assert_eq!(viewport.background, Rgba8::WHITE);
        assert!((viewport.max_fps - 60.0).abs() < f32::EPSILON);
    }

    #[test]
    fn errors_of_a_renderer_of_its_own_keep_their_source() {
        let inner = io::Error::other("the host exited");
        let error = RendererError::Failed(Box::new(inner));
        assert_eq!(error.to_string(), "the host exited");
        assert!(std::error::Error::source(&error).is_some());
        assert_eq!(ConsoleLevel::Warning.to_string(), "warning");
        assert!(ConsoleLevel::Error > ConsoleLevel::Info);
    }

    #[test]
    fn events_and_sinks_cross_threads() {
        fn assert_send<T: Send>() {}
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send::<RendererEvent>();
        assert_send_sync::<EventSink>();
        assert_send::<Box<dyn Renderer>>();
    }
}
