//! Single-threaded application runtime coordinating the terminal, graphics surfaces, and
//! renderers. See [`App`].

mod chrome;
mod hud;
mod options;
mod picture;
mod router;
mod surface;

use std::cmp::Reverse;
use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::time::{Duration, Instant};

use tgk_core::{
    Activity, CellPos, CellRect, CellSize, ColorScheme, Command, DialogAnswer, EventSink,
    FrameHandle, GridSize, InputEvent, Menu, PixelSize, PointerShape, Renderer, RendererError,
    RendererEvent, Rgba8, Viewport,
};
use tgk_protocol::kitty::{Delete, ImageId, Quiet};
use tgk_protocol::placeholder;
use tgk_protocol::reply::{GraphicsReply, Reply};
use tgk_protocol::sequence::{self, DecMode, Framing, KeyboardFlags};
use tgk_term::{
    Batch, BatchId, Capabilities, KeyEvent, Mode, MouseEvent, MouseKind, OpenError,
    ScrollDirection, Signal, TermEvent, Terminal, Tmux, TrySubmitError, WindowSize, WriteError,
};

use self::chrome::{Answer, Chrome, Palette, Pointer, Spot};
pub use self::chrome::{TextLayer, TextStyle, Toolbar, ToolbarAction};
use self::hud::{Hud, Status};
pub use self::options::{
    ColorCorrection, DynamicResolution, KeyChord, Keyboard, Options, Shortcuts,
};
pub use self::picture::frame_time;
pub use self::router::Clicks;
use self::router::{Routed, Router, Target};
use self::surface::Surface;
pub use self::surface::{DisplayMode, SurfaceId, SurfaceOptions};
use crate::ids::{FIRST_ID, IdAllocator, LAST_ID};
use crate::image::ImageError;
use crate::metrics::{FrameRecord, Metrics};
use crate::presenter::{
    Anchoring, Config, Geometry, PresentError, Presenter, ScaleConfig, Sent, frame_interval,
    next_slot,
};
use crate::trace::Trace;
use crate::transport::{Stager, SystemStore, Transport};

/// Capacity of the internal event channel before background senders apply backpressure.
const CHANNEL_LEN: usize = 1024;

/// How long a renderer waits between retries when the event channel is full.
const FULL_CHANNEL_RETRY: Duration = Duration::from_millis(1);

/// Maximum queued events drained per loop iteration so an input burst cannot starve frame output.
const DRAIN_LEN: usize = 256;

/// Timeout for terminal cursor-position queries.
const CURSOR_TIMEOUT: Duration = Duration::from_secs(1);

/// Timeout waiting for a renderer to return its selected text during a copy operation.
const COPY_TIMEOUT: Duration = Duration::from_secs(1);

/// Maximum byte size copied via OSC 52 (terminals impose limits on base64-encoded escape payloads).
const MAX_CLIPBOARD: usize = 1 << 20;

/// Z-index threshold below which Kitty and Ghostty render images beneath cells with explicit
/// background colors.
const BACKGROUNDS: i32 = i32::MIN / 2;

/// Stacking order for fullscreen surfaces so chrome dialogs and menus render on top.
const BEHIND_TEXT: i32 = BACKGROUNDS - 1;

/// Stacking order for the toolbar bitmap so opaque chrome cells cover it while transparent cells
/// let it show through.
const TOOLBAR_Z: i32 = BEHIND_TEXT;

/// Reserved internal surface ID for the toolbar bitmap (never exposed to callers).
const TOOLBAR: SurfaceId = SurfaceId(0);

/// Maximum time chrome and text-layer updates wait for a frame submitted after them, so a frame
/// held up by the terminal cannot stall them.
const CHROME_WAIT: Duration = Duration::from_millis(50);

/// Internal events funneled from background threads into the main [`App`] event loop.
#[derive(Debug)]
pub(crate) enum EngineEvent {
    /// Terminal input, replies, resizes, signals, and writer completions, paired with their
    /// arrival time. Timestamped on the source thread because the event loop may be busy encoding
    /// a frame.
    Term(TermEvent, Instant),
    /// Event from a surface's renderer, tagged with its generation so stale events from a
    /// replaced renderer are ignored.
    Renderer(SurfaceId, u32, RendererEvent),
    /// Event from a detached renderer registered via [`App::renderer_sink`].
    Detached(RendererId, RendererEvent),
}

/// Identifier for a detached renderer managed directly by the application via
/// [`App::renderer_sink`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RendererId(u32);

impl fmt::Display for RendererId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "renderer {}", self.0)
    }
}

impl From<TermEvent> for EngineEvent {
    fn from(event: TermEvent) -> Self {
        Self::Term(event, Instant::now())
    }
}

/// Result of one iteration of [`App::next`].
#[derive(Debug)]
#[non_exhaustive]
pub enum Step {
    /// An event for the application to handle.
    Event(Event),
    /// The caller-provided deadline elapsed with no application event.
    Timeout,
    /// The session ended; the caller should break out of its loop and call [`App::close`].
    Exit(Exit),
}

/// Application-level events returned by [`App::next`].
#[derive(Debug)]
#[non_exhaustive]
pub enum Event {
    /// A key event not consumed by runtime shortcuts or any focused surface, or explicitly
    /// claimed via [`Shortcuts::application`].
    Key(KeyEvent),
    /// A mouse event outside all interactive surfaces and chrome widgets.
    Mouse(MouseEvent),
    /// Bracketed paste text received when no interactive surface or chrome input has focus.
    Paste(String),
    /// Input routed to an interactive surface that has no attached [`Renderer`] (whose frames are
    /// submitted manually via [`App::present`]). Coordinates are in surface device pixels.
    Input(SurfaceId, InputEvent),
    /// The surface is ready for its next frame (after [`App::request_redraw`] or a resize). Render
    /// and submit the frame via [`App::present`].
    Redraw(SurfaceId),
    /// The terminal window gained (`true`) or lost (`false`) focus.
    Focus(bool),
    /// The terminal grid was resized and surfaces have been laid out to match.
    Resized(GridSize),
    /// A status-row prompt opened by [`App::prompt`] finished (`Some(text)` on Enter, `None` on
    /// Escape/cancel).
    Prompt(Option<String>),
    /// The user clicked a toolbar button or submitted an address in the toolbar set via
    /// [`App::set_toolbar`].
    Toolbar(ToolbarAction),
    /// A [`RendererEvent`] emitted by a surface's renderer that the runtime does not handle
    /// internally (navigation state, titles, console output, errors, shutdown). Frames and UI
    /// requests (pointer shapes, link previews, tooltips, dialogs, menus, clipboard, notices) are
    /// handled automatically by `App`.
    Surface(SurfaceId, RendererEvent),
    /// Any [`RendererEvent`] (including frames) emitted by a detached renderer registered via
    /// [`App::renderer_sink`].
    Renderer(RendererId, RendererEvent),
}

/// Reason why the application session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Exit {
    /// The user pressed a configured quit shortcut.
    Quit,
    /// A termination signal (such as `SIGINT` or `SIGTERM`) was received.
    Signal(Signal),
    /// Terminal input reached EOF (the terminal closed or disconnected).
    InputEnded,
}

/// Errors returned by [`App`] operations.
#[derive(Debug)]
#[non_exhaustive]
pub enum AppError {
    /// Failed to open or initialize the terminal.
    Terminal(OpenError),
    /// The terminal lacks Terminal Graphics Protocol support.
    NoGraphics,
    /// Running inside `tmux` with `allow-passthrough` disabled.
    NoPassthrough,
    /// The terminal did not report its cell pixel dimensions.
    NoCellSize,
    /// The terminal did not answer a cursor-position query needed for inline placement.
    NoCursorPosition,
    /// The requested [`DisplayMode`] leaves zero cells available for the surface.
    NoRoom(DisplayMode),
    /// No surface exists with the given [`SurfaceId`].
    NoSurface(SurfaceId),
    /// Writing output to the terminal failed.
    Write(WriteError),
    /// Encoding or staging a frame failed.
    Present(PresentError),
    /// Starting or controlling a [`Renderer`] failed.
    Renderer(RendererError),
    /// The terminal rejected a graphics command.
    Graphics(GraphicsReply),
    /// Failed to read or decode an image file.
    Image(ImageError),
    /// Timed out waiting for a reply from the terminal.
    NoAnswer,
    /// The session ended while waiting for a terminal reply.
    Interrupted(Exit),
    /// An OS I/O operation failed.
    Io {
        /// Short description of the operation that failed.
        action: &'static str,
        /// Underlying I/O error.
        source: io::Error,
    },
}

impl AppError {
    /// Returns [`Self::NoPassthrough`] when running under `tmux` with passthrough disabled, or
    /// [`Self::NoGraphics`] otherwise.
    #[must_use]
    pub fn no_graphics(capabilities: &Capabilities) -> Self {
        if capabilities.passthrough_off() {
            Self::NoPassthrough
        } else {
            Self::NoGraphics
        }
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Terminal(error) => error.fmt(f),
            Self::NoGraphics => f.write_str(
                "this terminal lacks Terminal Graphics Protocol support (run `tg doctor` to diagnose)",
            ),
            Self::NoPassthrough => write!(
                f,
                "tmux is blocking graphics passthrough; enable it with `{}`",
                Tmux::PASSTHROUGH_ON
            ),
            Self::NoCellSize => f.write_str("terminal did not report its cell size in pixels"),
            Self::NoCursorPosition => {
                f.write_str("terminal did not report the cursor position")
            }
            Self::NoRoom(mode) => write!(f, "not enough screen space for surface ({mode:?})"),
            Self::NoSurface(id) => write!(f, "no surface with id {id}"),
            Self::Write(error) => error.fmt(f),
            Self::Present(error) => error.fmt(f),
            Self::Renderer(error) => error.fmt(f),
            Self::Graphics(reply) => match &reply.outcome {
                Err(error) => write!(f, "terminal rejected graphics command: {error}"),
                Ok(()) => f.write_str("terminal rejected graphics command"),
            },
            Self::Image(error) => error.fmt(f),
            Self::NoAnswer => f.write_str("timed out waiting for a reply from the terminal"),
            Self::Interrupted(Exit::Quit) => f.write_str("interrupted by quit shortcut"),
            Self::Interrupted(Exit::Signal(signal)) => write!(f, "interrupted by {signal}"),
            Self::Interrupted(Exit::InputEnded) => f.write_str("terminal input closed"),
            Self::Io { action, source } => write!(f, "failed to {action}: {source}"),
        }
    }
}

impl std::error::Error for AppError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Terminal(error) => Some(error),
            Self::Write(error) => Some(error),
            Self::Present(error) => Some(error),
            Self::Renderer(error) => Some(error),
            Self::Io { source, .. } => Some(source),
            Self::Image(error) => Some(error),
            Self::Graphics(reply) => reply
                .outcome
                .as_ref()
                .err()
                .map(|error| error as &(dyn std::error::Error + 'static)),
            Self::NoGraphics
            | Self::NoPassthrough
            | Self::NoAnswer
            | Self::Interrupted(_)
            | Self::NoCellSize
            | Self::NoCursorPosition
            | Self::NoRoom(_)
            | Self::NoSurface(_) => None,
        }
    }
}

impl From<PresentError> for AppError {
    fn from(error: PresentError) -> Self {
        Self::Present(error)
    }
}

/// Tracks what an in-flight terminal fence (`DA1` query) belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fence {
    /// Start of a frame on a live surface, answered as soon as the terminal reaches it.
    Start(SurfaceId, u64),
    /// A presented frame on a live surface.
    Frame(SurfaceId, u64),
    /// A frame whose surface was already removed.
    Orphan,
    /// A static image displayed via [`App::show_image`].
    Image(ImageId),
}

/// Main runtime for a `tgk` application, managing the terminal, surfaces, renderers, and chrome.
///
/// `App` owns all mutable runtime state on a single thread. Background threads (terminal I/O,
/// signals, and renderers) communicate through a single bounded channel, so calling [`App::next`]
/// drives frame pacing, flow-control fences, resizes, input routing, and UI chrome while returning
/// only the events your application needs to act on.
///
/// # Example
///
/// ```no_run
/// use tgk::{App, DisplayMode, Options, PixelSource, Step, SurfaceOptions};
///
/// let mut app = App::open(Options::default())?;
/// let (source, frames) = PixelSource::new();
/// let surface = app.add_surface(
///     DisplayMode::Fullscreen { chrome_rows: 0 },
///     SurfaceOptions::default(),
///     Some(Box::new(source)),
/// )?;
/// // Another thread can render frames and send them via `frames.send(...)`.
/// # let _ = (surface, frames);
/// loop {
///     match app.next(None)? {
///         Step::Exit(_) => break,
///         Step::Event(event) => println!("{event:?}"),
///         _ => {}
///     }
/// }
/// app.close()?;
/// # Ok::<(), tgk::AppError>(())
/// ```
pub struct App {
    /// `None` after [`App::close`] has taken ownership.
    terminal: Option<Terminal>,
    receiver: Receiver<EngineEvent>,
    sender: SyncSender<EngineEvent>,
    options: Options,
    ids: IdAllocator,
    surfaces: Vec<Surface>,
    next_surface: u32,
    next_renderer: u32,
    /// FIFO queue of fences sent to the terminal and awaiting `DA1` replies.
    fences: VecDeque<Fence>,
    /// Outgoing batches waiting for space in the terminal writer queue.
    outbox: VecDeque<(Batch, Option<Fence>)>,
    /// Fences belonging to batches submitted to the writer thread but not yet flushed to the fd.
    /// Fence timeouts start counting only once the bytes have actually been written.
    unwritten: VecDeque<(BatchId, Fence)>,
    events: VecDeque<Event>,
    /// Graphics errors reported for [`App::show_image`] calls, drained once their fence completes.
    refused: Vec<GraphicsReply>,
    exit: Option<Exit>,
    grid: GridSize,
    cell: Option<CellSize>,
    /// Last cursor row reported by the terminal.
    cursor: Option<u32>,
    /// Whether the alternate screen buffer is active.
    alternate: bool,
    window: Window,
    hud: Hud,
    chrome: Chrome,
    trace: Option<Trace>,
    router: Router,
    /// Scratch buffer reused across input routing passes.
    routed: Vec<Routed>,
    /// Whether interactive input modes (mouse, bracketed paste, keyboard) have been enabled.
    interactive: bool,
    /// Pending cursor-position queries in FIFO order matching terminal replies.
    cursor_queries: VecDeque<CursorQuery>,
    /// Last pointer position in device pixels from the grid's top-left corner.
    pointer: Option<(i64, i64)>,
    /// Last pointer cursor shape sent to the terminal.
    shape: PointerShape,
    /// Active copy request `(surface_id, deadline)` waiting for [`RendererEvent::Selection`].
    copying: Option<(SurfaceId, Instant)>,
    /// Escape-sequence framing (`Direct` or `Tmux` passthrough).
    framing: Framing,
    /// Policy controlling which surfaces render via Unicode placeholders.
    placeholders: Placeholders,
}

/// Controls which surfaces are displayed via Unicode placeholder text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placeholders {
    /// Direct graphics placements everywhere.
    None,
    /// Use placeholders only for surfaces placed below cell backgrounds when the terminal does
    /// not support negative z-index below backgrounds ([`Capabilities::draws_below_cell_backgrounds`]).
    BelowBackgrounds,
    /// Use placeholders for every surface (required inside `tmux` or when forced by options).
    All,
}

impl Placeholders {
    fn through_text(self, z: i32) -> bool {
        match self {
            Self::All => true,
            Self::BelowBackgrounds => z < BACKGROUNDS,
            Self::None => false,
        }
    }
}

impl fmt::Debug for App {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("App")
            .field("surfaces", &self.surfaces)
            .field("grid", &self.grid)
            .field("cell", &self.cell)
            .field("fences", &self.fences.len())
            .field("outbox", &self.outbox.len())
            .field("exit", &self.exit)
            .finish_non_exhaustive()
    }
}

impl App {
    /// Opens the terminal, probes its capabilities, and initializes the runtime.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Terminal`] if opening the terminal fails, or [`AppError::Io`] if
    /// creating the optional trace file fails.
    pub fn open(options: Options) -> Result<Self, AppError> {
        let (sender, receiver) = mpsc::sync_channel(CHANNEL_LEN);
        let trace = options
            .trace
            .as_deref()
            .map(Trace::create)
            .transpose()
            .map_err(|source| AppError::Io {
                action: "create trace file",
                source,
            })?;
        let terminal =
            Terminal::open(options.terminal.clone(), sender.clone()).map_err(AppError::Terminal)?;
        let capabilities = terminal.capabilities();
        let grid = capabilities
            .window
            .map_or(GridSize::new(80, 24), |window| window.grid);
        let cell = capabilities.effective_cell_size();
        let graphics = capabilities.graphics.is_supported();
        let palette = Palette::new(
            capabilities.foreground.unwrap_or(Rgba8::WHITE),
            capabilities.background.unwrap_or(Rgba8::BLACK),
        );
        let framing = capabilities.framing();
        let placeholders = if options.placeholders || capabilities.tmux.is_some() {
            Placeholders::All
        } else if capabilities.draws_below_cell_backgrounds() {
            Placeholders::None
        } else {
            Placeholders::BelowBackgrounds
        };
        let mut app = Self {
            terminal: Some(terminal),
            receiver,
            sender,
            options,
            ids: IdAllocator::new(),
            surfaces: Vec::new(),
            next_surface: 1,
            next_renderer: 1,
            fences: VecDeque::new(),
            outbox: VecDeque::new(),
            unwritten: VecDeque::new(),
            events: VecDeque::new(),
            refused: Vec::new(),
            exit: None,
            grid,
            cell,
            cursor: None,
            alternate: false,
            window: Window {
                visible: true,
                focused: true,
            },
            hud: Hud::default(),
            chrome: Chrome::new(grid, palette, placeholders.through_text(TOOLBAR_Z)),
            trace,
            router: Router::new(),
            routed: Vec::new(),
            interactive: false,
            cursor_queries: VecDeque::new(),
            pointer: None,
            shape: PointerShape::Default,
            copying: None,
            framing,
            placeholders,
        };
        if graphics {
            // Send a harmless delete to abort any incomplete chunked graphics upload left over
            // by a previous crashed process.
            let mut batch = app.batch();
            Delete::image(app.ids.allocate())
                .quiet(Quiet::Silent)
                .framing(framing)
                .encode(&mut batch);
            app.submit(batch)?;
        }
        Ok(app)
    }

    fn terminal(&self) -> &Terminal {
        self.terminal
            .as_ref()
            .expect("terminal remains open until App::close")
    }

    fn terminal_mut(&mut self) -> &mut Terminal {
        self.terminal
            .as_mut()
            .expect("terminal remains open until App::close")
    }

    /// Returns the detected terminal capabilities.
    #[must_use]
    pub fn capabilities(&self) -> &Capabilities {
        self.terminal().capabilities()
    }

    /// Returns the active color correction mode (with [`ColorCorrection::Auto`] resolved for
    /// this terminal).
    #[must_use]
    pub fn color_correction(&self) -> ColorCorrection {
        self.options.color_correction.resolve(self.capabilities())
    }

    /// Returns `true` if stdout is connected to a terminal rather than a pipe or file.
    #[must_use]
    pub fn stdout_is_terminal(&self) -> bool {
        self.terminal().stdout_is_terminal()
    }

    /// Returns the current terminal grid dimensions in columns and rows.
    #[must_use]
    pub fn grid(&self) -> GridSize {
        self.grid
    }

    /// Returns the size of a single terminal cell in device pixels, if known.
    #[must_use]
    pub fn cell_size(&self) -> Option<CellSize> {
        self.cell
    }

    /// Returns the configured maximum frame rate cap for surfaces.
    #[must_use]
    pub fn max_fps(&self) -> f64 {
        self.options.max_fps
    }

    /// Returns the active graphics transport (either the override from [`Options`] or the
    /// fastest transport supported by the terminal).
    #[must_use]
    pub fn transport(&self) -> Transport {
        self.options.transport.unwrap_or_else(|| {
            Transport::working(&self.capabilities().graphics)
                .next()
                .unwrap_or(Transport::Inline)
        })
    }

    /// Creates and mounts a graphics surface in `mode`.
    ///
    /// Pass `Some(renderer)` to let `App` drive a [`Renderer`] automatically, or `None` if you
    /// want to push frames manually with [`App::present`]. Fullscreen surfaces enter the alternate
    /// screen; inline surfaces reserve rows below the current cursor position.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal lacks graphics support or cell dimensions, there is not
    /// enough room for `mode`, an inline cursor query fails, or starting `renderer` fails.
    pub fn add_surface(
        &mut self,
        mode: DisplayMode,
        options: SurfaceOptions,
        renderer: Option<Box<dyn Renderer>>,
    ) -> Result<SurfaceId, AppError> {
        if !self.capabilities().graphics.is_supported() {
            return Err(AppError::no_graphics(self.capabilities()));
        }
        let cell = self.cell.ok_or(AppError::NoCellSize)?;
        let rect = match mode {
            DisplayMode::Fullscreen { .. } => {
                self.enter_alternate_screen()?;
                surface::cells(mode, self.grid, 0, self.chrome.toolbar_rows())
            }
            // Placeholder inline surfaces print directly at the cursor, so screen row doesn't matter.
            DisplayMode::Inline { .. }
                if self.placeholders.through_text(stacking(mode, options)) =>
            {
                surface::cells(mode, self.grid, 0, 0)
            }
            DisplayMode::Inline { rows, .. } => {
                let anchor = self.make_room(rows)?;
                surface::cells(mode, self.grid, anchor, 0)
            }
            DisplayMode::Region(_) | DisplayMode::Embedded { .. } => {
                surface::cells(mode, self.grid, 0, 0)
            }
        }
        .ok_or(AppError::NoRoom(mode))?;
        let id = SurfaceId(self.next_surface);
        self.next_surface += 1;
        let mut surface = self.new_surface(id, mode, options, Geometry::of(rect, cell), renderer);
        let size = surface.presenter.geometry().size();
        if let Some(renderer) = surface.renderer.as_mut() {
            let sink = self.surface_sink(id, 0, Arc::clone(&surface.stopping));
            renderer
                .start(self.viewport(size), sink)
                .map_err(AppError::Renderer)?;
        }
        info!(
            "{id}: {mode:?} at {}, {} cells of {cell}, {}",
            rect.pos().col,
            rect.size(),
            surface.metrics.transport()
        );
        warn_of_quota(id, size);
        self.surfaces.push(surface);
        self.write_placeholders(self.surfaces.len() - 1)?;
        if self.surfaces.last().is_some_and(Surface::takes_input) {
            self.enter_interactive_modes()?;
            if self.router.focus().is_none() {
                self.set_focus(Some(id))?;
            }
        }
        // Notify the new renderer of its initial activity state even if it didn't take focus.
        self.update_activity();
        Ok(id)
    }

    fn new_surface(
        &mut self,
        id: SurfaceId,
        mode: DisplayMode,
        options: SurfaceOptions,
        geometry: Geometry,
        renderer: Option<Box<dyn Renderer>>,
    ) -> Surface {
        let transport = self.transport();
        let config = self.config(mode, options, transport);
        let stager = Stager::new(transport, Box::new(SystemStore));
        Surface {
            id,
            mode,
            options,
            presenter: Presenter::new(geometry, config, stager, &mut self.ids),
            renderer,
            metrics: Metrics::new(transport),
            alternate: self.alternate,
            ended: false,
            stopping: Arc::default(),
            stocked: 0,
            activity: None,
            pointer_shape: PointerShape::Default,
            renderer_generation: 0,
            selections_asked: 0,
            named: None,
            redraw: false,
            last_redraw: None,
            carries_chrome: None,
        }
    }

    /// Creates the event sink for a surface's renderer. When the event channel is full, the
    /// renderer waits for room until `stopping` is set; the app stops receiving events while
    /// stopping a renderer, so without that flag both would wait on each other forever.
    fn surface_sink(&self, id: SurfaceId, generation: u32, stopping: Arc<AtomicBool>) -> EventSink {
        let sender = self.sender.clone();
        EventSink::new(move |event| {
            let mut event = EngineEvent::Renderer(id, generation, event);
            loop {
                event = match sender.try_send(event) {
                    Ok(()) => return true,
                    Err(TrySendError::Full(event)) if !stopping.load(Ordering::Relaxed) => event,
                    Err(_) => return false,
                };
                std::thread::sleep(FULL_CHANNEL_RETRY);
            }
        })
    }

    /// Replaces the [`Renderer`] attached to surface `id`, stopping the previous one.
    ///
    /// Useful for recovering after a renderer crashes. The new renderer is started with the
    /// surface's current viewport, and any lingering events, dialogs, or menus from the old
    /// renderer are discarded.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NoSurface`] if `id` does not exist, or [`AppError::Renderer`] if
    /// starting the replacement renderer fails.
    pub fn replace_renderer(
        &mut self,
        id: SurfaceId,
        mut renderer: Box<dyn Renderer>,
    ) -> Result<(), AppError> {
        let surface = self.surface_mut(id)?;
        let generation = surface.renderer_generation.wrapping_add(1);
        let size = surface.presenter.geometry().size();
        let stopping = Arc::default();
        let sink = self.surface_sink(id, generation, Arc::clone(&stopping));
        renderer
            .start(self.viewport(size), sink)
            .map_err(AppError::Renderer)?;
        let surface = self.surface_mut(id)?;
        surface.stop_renderer();
        surface.renderer = Some(renderer);
        surface.stopping = stopping;
        surface.renderer_generation = generation;
        surface.activity = None;
        surface.pointer_shape = PointerShape::Default;
        surface.selections_asked = 0;
        // Reset held input and pending copy state since the new renderer never saw them.
        self.router.forget_held(id);
        if self.copying.is_some_and(|(asked, _)| asked == id) {
            self.copying = None;
        }
        self.chrome.forget(id);
        self.update_activity();
        self.update_pointer_shape();
        Ok(())
    }

    /// Returns the interactive surface that currently has keyboard focus, if any.
    #[must_use]
    pub fn focus(&self) -> Option<SurfaceId> {
        self.router.focus()
    }

    /// Moves keyboard focus to interactive surface `id`, or clears focus with `None`.
    ///
    /// The first interactive surface receives focus automatically, and clicking any interactive
    /// surface moves focus to it.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NoSurface`] if `id` does not refer to an interactive surface.
    pub fn set_focus(&mut self, id: Option<SurfaceId>) -> Result<(), AppError> {
        if let Some(id) = id
            && !self.surface(id).is_some_and(Surface::takes_input)
        {
            return Err(AppError::NoSurface(id));
        }
        self.router.set_focus(id, &mut self.routed);
        self.deliver();
        self.update_activity();
        Ok(())
    }

    /// Enables terminal input modes required by interactive surfaces (mouse reporting, pointer
    /// shapes, bracketed paste, and on the main screen, keyboard protocol and focus reports).
    fn enter_interactive_modes(&mut self) -> Result<(), AppError> {
        if self.interactive {
            return Ok(());
        }
        let capabilities = self.capabilities();
        let mut modes = Vec::new();
        if self.options.mouse {
            modes.push(Mode::Mouse {
                pixels: capabilities.supports(DecMode::MOUSE_SGR_PIXELS),
            });
            // Enable custom pointer shapes; automatically reset on exit.
            modes.push(Mode::PointerShapes(self.framing));
        }
        if capabilities.supports(DecMode::BRACKETED_PASTE) {
            modes.push(Mode::BracketedPaste);
        }
        if !self.alternate {
            if capabilities.keyboard.is_some() {
                modes.push(Mode::KEYBOARD);
            }
            if capabilities.supports(DecMode::FOCUS_REPORTS) {
                modes.push(Mode::FocusReports);
            }
        }
        self.enter_modes(modes)?;
        self.interactive = true;
        Ok(())
    }

    /// Flushes pending outbox batches before applying terminal mode changes in order.
    fn enter_modes(&mut self, modes: Vec<Mode>) -> Result<(), AppError> {
        self.drain_outbox()?;
        for mode in modes {
            self.terminal_mut().enter(mode).map_err(AppError::Write)?;
        }
        Ok(())
    }

    fn config(&self, mode: DisplayMode, options: SurfaceOptions, transport: Transport) -> Config {
        let embedded = matches!(mode, DisplayMode::Embedded { .. });
        let text = self.placeholders.through_text(stacking(mode, options));
        // Embedded placeholders (owned by another program) and inline placeholders (which may
        // have scrolled) cannot be rewritten in place with a new image ID.
        let anchoring = if embedded || (text && matches!(mode, DisplayMode::Inline { .. })) {
            Anchoring::FixedText
        } else if text {
            Anchoring::Text
        } else {
            Anchoring::Cells
        };
        let capabilities = self.capabilities();
        Config {
            transport,
            tile_size: self.options.tile_size,
            tiling_threshold: self.options.tiling_threshold,
            synchronized: self.synchronized(),
            z_index: stacking(mode, options),
            max_fps: self.options.max_fps,
            credits: self.options.credits,
            scale: ScaleConfig {
                enabled: match self.options.dynamic_resolution {
                    DynamicResolution::On => true,
                    DynamicResolution::Off => false,
                    DynamicResolution::Auto => options.live,
                },
                min_scale: self.options.min_scale,
                prefer: self.options.prefer,
            },
            anchoring,
            acknowledged: !embedded,
            updates: capabilities.graphics.updates,
            atomic: capabilities.replaces_images_atomically(),
            transient: capabilities.accepts_transient_hint(),
            old_kitty: capabilities.edits_like_old_kitty(),
            framing: self.framing,
            color_correction: self.color_correction(),
            ..Config::default()
        }
    }

    /// Builds a [`Viewport`] for a renderer of `size` device pixels using this terminal's
    /// device pixel ratio, color scheme, background color, and frame rate cap.
    ///
    /// Surfaces pass this to their renderers automatically; use this when driving a detached
    /// renderer directly.
    #[must_use]
    pub fn viewport(&self, size: PixelSize) -> Viewport {
        let capabilities = self.capabilities();
        #[expect(
            clippy::cast_possible_truncation,
            reason = "frame rates fit in f32 without precision loss"
        )]
        let fps = self.options.max_fps as f32;
        Viewport::new(size)
            .with_device_pixel_ratio(self.device_pixel_ratio())
            .with_colors(
                self.options
                    .color_scheme
                    .or_else(|| capabilities.content_scheme())
                    .unwrap_or(ColorScheme::Dark),
                capabilities.background.unwrap_or(Rgba8::BLACK),
            )
            .with_max_fps(fps)
    }

    /// Returns the device-pixels-per-CSS-pixel ratio (configured override or inferred from the
    /// terminal's cell size).
    #[must_use]
    pub fn device_pixel_ratio(&self) -> f32 {
        self.options
            .device_pixel_ratio
            .unwrap_or_else(|| self.capabilities().device_pixel_ratio())
    }

    /// Allocates an [`EventSink`] for a detached renderer that is not attached to a surface (for
    /// example, an off-screen page capture).
    ///
    /// Every event emitted into the sink—including frames—is delivered via [`App::next`] as
    /// [`Event::Renderer`] with the returned [`RendererId`]. The caller owns the renderer and is
    /// responsible for stopping it.
    pub fn renderer_sink(&mut self) -> (RendererId, EventSink) {
        let id = RendererId(self.next_renderer);
        self.next_renderer += 1;
        let sender = self.sender.clone();
        let sink =
            EventSink::new(move |event| sender.send(EngineEvent::Detached(id, event)).is_ok());
        (id, sink)
    }

    /// Enters the alternate screen and associated terminal modes once.
    fn enter_alternate_screen(&mut self) -> Result<(), AppError> {
        if self.alternate {
            return Ok(());
        }
        let capabilities = self.capabilities();
        let mut modes = vec![Mode::AlternateScreen, Mode::HiddenCursor];
        // Keyboard flags are tracked per screen buffer, so push them after switching.
        if capabilities.keyboard.is_some() {
            modes.push(Mode::KEYBOARD);
        }
        for (mode, entered) in [
            (DecMode::IN_BAND_RESIZE, Mode::InBandResize),
            (DecMode::FOCUS_REPORTS, Mode::FocusReports),
            (DecMode::VISIBILITY_REPORTS, Mode::VisibilityReports),
        ] {
            if capabilities.supports(mode) {
                modes.push(entered);
            }
        }
        self.enter_modes(modes)?;
        self.alternate = true;
        Ok(())
    }

    /// Pumps incoming events until `done` returns `true`, `deadline` expires, or (when
    /// `interruptible` is `true`) the session ends.
    fn wait_until(
        &mut self,
        deadline: Instant,
        interruptible: bool,
        mut done: impl FnMut(&Self) -> bool,
    ) -> Result<Wait, AppError> {
        loop {
            if done(self) {
                return Ok(Wait::Done);
            }
            if interruptible && self.exit.is_some() {
                return Ok(Wait::Ended);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(Wait::Expired);
            }
            if let Ok(event) = self.receiver.recv_timeout(deadline - now) {
                self.handle(event)?;
            }
        }
    }

    fn interruption(&self) -> AppError {
        AppError::Interrupted(self.exit.clone().unwrap_or(Exit::Quit))
    }

    /// Reserves `rows` lines below the cursor (scrolling if needed), queries the resulting cursor
    /// row, and returns the starting row for an inline surface. Leaves the cursor below it.
    fn make_room(&mut self, rows: u16) -> Result<u16, AppError> {
        let rows = rows.clamp(1, self.grid.rows.saturating_sub(1).max(1));
        let mut batch = self.batch();
        batch.push(b'\r');
        batch.extend(std::iter::repeat_n(b'\n', usize::from(rows)));
        self.terminal().query_cursor_position(&mut batch);
        self.cursor_queries.push_back(CursorQuery::Room);
        self.submit(batch)?;
        let row = self.wait_cursor()?;
        let row = u16::try_from(row).unwrap_or(u16::MAX);
        Ok(row.saturating_sub(rows))
    }

    /// Waits for a cursor-position reply while still processing other incoming events.
    fn wait_cursor(&mut self) -> Result<u32, AppError> {
        self.cursor = None;
        let deadline = Instant::now() + CURSOR_TIMEOUT;
        let waited = self.wait_until(deadline, true, |app| app.cursor.is_some())?;
        let row = self.cursor.take().filter(|_| waited != Wait::Ended);
        if row.is_none() {
            // Mark the timed-out query abandoned so a late reply is ignored.
            if let Some(query) = self
                .cursor_queries
                .iter_mut()
                .rev()
                .find(|query| **query == CursorQuery::Room)
            {
                *query = CursorQuery::Abandoned;
            }
        }
        match row {
            Some(row) => Ok(row),
            None if waited == Wait::Ended => Err(self.interruption()),
            None => Err(AppError::NoCursorPosition),
        }
    }

    /// Waits until the batch containing `fence` has been written to the terminal fd.
    fn wait_written(&mut self, fence: Fence) -> Result<(), AppError> {
        let forever = Instant::now() + Duration::from_hours(24);
        match self.wait_until(forever, true, |app| app.is_written(fence))? {
            Wait::Done => Ok(()),
            Wait::Expired => Err(AppError::NoAnswer),
            Wait::Ended => Err(self.interruption()),
        }
    }

    /// Waits up to `timeout` for the terminal to acknowledge `fence`.
    fn wait_for_fence(&mut self, fence: Fence, timeout: Duration) -> Result<(), AppError> {
        let deadline = Instant::now() + timeout;
        match self.wait_until(deadline, true, |app| !app.fences.contains(&fence))? {
            Wait::Done => Ok(()),
            Wait::Expired => Err(AppError::NoAnswer),
            Wait::Ended => Err(self.interruption()),
        }
    }

    /// Deletes images from the terminal.
    ///
    /// When `all` is `false`, deletes only images with IDs in [`TGK_IDS`](crate::TGK_IDS)
    /// (both visible and in scrollback). When `all` is `true`, deletes every visible image on
    /// screen.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Write`] if writing the delete command fails.
    pub fn clear_images(&mut self, all: bool) -> Result<(), AppError> {
        let delete = if all {
            Delete::visible()
        } else {
            Delete::range(FIRST_ID, LAST_ID)
        };
        let mut batch = self.batch();
        delete
            .free()
            .quiet(Quiet::Silent)
            .framing(self.framing)
            .encode(&mut batch);
        self.submit(batch)
    }

    /// Submits a frame directly to a surface that has no attached [`Renderer`].
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NoSurface`] if no surface exists with `id`.
    pub fn present(&mut self, id: SurfaceId, frame: FrameHandle) -> Result<(), AppError> {
        self.surface_mut(id)?;
        self.submit_frame(id, frame);
        Ok(())
    }

    /// Submits `frame` to surface `id` and tags it to carry any pending chrome or text-layer
    /// updates so cells and pixels land in the same synchronized update.
    fn submit_frame(&mut self, id: SurfaceId, frame: FrameHandle) {
        let stale = self.chrome.is_stale();
        if let Ok(surface) = self.surface_mut(id) {
            surface.presenter.submit(frame);
            if stale {
                surface.carries_chrome.get_or_insert_with(Instant::now);
            }
        }
    }

    /// Requests an [`Event::Redraw`] once surface `id` is ready for another frame.
    ///
    /// The event fires as soon as the surface has no frame waiting to present (immediately if
    /// idle, or once the last submitted frame finishes presenting), capped at [`Options::max_fps`]
    /// even if you skip presenting a frame. Drawing in response to [`Event::Redraw`] paces
    /// animation to the terminal's frame rate without rendering frames that would be dropped.
    /// Repeated calls before the event fires are coalesced, and no redraws fire while the terminal
    /// window is hidden. Surfaces without a [`Renderer`] also receive an [`Event::Redraw`]
    /// automatically when resized.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NoSurface`] if no surface exists with `id`.
    pub fn request_redraw(&mut self, id: SurfaceId) -> Result<(), AppError> {
        self.surface_mut(id)?.redraw = true;
        Ok(())
    }

    /// Returns the application's [`TextLayer`] for drawing styled terminal text over graphics
    /// surfaces.
    pub fn text(&mut self) -> &mut TextLayer {
        self.chrome.text_mut()
    }

    /// Sets the mouse pointer shape shown over interactive surface `id` (for example,
    /// [`PointerShape::Pointer`] over a clickable area).
    ///
    /// Intended for surfaces without an attached [`Renderer`]; a renderer's own
    /// [`RendererEvent::PointerShape`] events take precedence.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NoSurface`] if no surface exists with `id`.
    pub fn set_pointer_shape(
        &mut self,
        id: SurfaceId,
        shape: PointerShape,
    ) -> Result<(), AppError> {
        let surface = self.surface_mut(id)?;
        if surface.pointer_shape != shape {
            surface.pointer_shape = shape;
            self.update_pointer_shape();
        }
        Ok(())
    }

    /// Emits Unicode placeholder cells for surface `index` when placeholder mode is active
    /// (except for embedded surfaces, whose host prints their placeholders).
    fn write_placeholders(&mut self, index: usize) -> Result<(), AppError> {
        let surface = &mut self.surfaces[index];
        let (mode, geometry) = (surface.mode, surface.presenter.geometry());
        let printed =
            surface.presenter.shows_text() && !matches!(mode, DisplayMode::Embedded { .. });
        let Some(writer) = surface.placeholder_writer().filter(|_| printed) else {
            return Ok(());
        };
        let inline = matches!(mode, DisplayMode::Inline { .. });
        if !inline {
            surface.named = Some(surface.presenter.image_id());
        }
        let mut batch = self.batch();
        if inline {
            print_placeholders(&writer, &mut batch);
        } else {
            for row in 0..writer.rows() {
                let at = geometry.origin.row.saturating_add(row);
                sequence::cursor_to(&mut batch, geometry.origin.col, at);
                writer.write_row(row, &mut batch);
            }
            if self.alternate {
                // The placeholder rows just written cover this surface's cells, so those cells are
                // now known. The chrome keeps what it knew about all other cells—right after a
                // resize, it doesn't know what they show, so they still get rewritten.
                self.chrome.invalidate_rect(geometry.rect());
            } else {
                // On the main screen, scrolling or reflow that moved this surface may have moved
                // the chrome too, so redraw all of the chrome's own cells.
                self.chrome.invalidate();
            }
        }
        self.update_beneath();
        self.submit(batch)
    }

    /// Rewrites uncovered placeholder cells when a surface swaps to its alternate image ID (e.g.,
    /// after a dynamic resolution change).
    fn rename_placeholders(&mut self, index: usize, batch: &mut Vec<u8>) {
        let surface = &mut self.surfaces[index];
        let id = surface.presenter.image_id();
        if surface.named.is_none_or(|named| named == id) {
            return;
        }
        let origin = surface.presenter.geometry().origin;
        let Some(writer) = surface.placeholder_writer() else {
            return;
        };
        surface.named = Some(id);
        let chrome = &self.chrome;
        write_uncovered(&writer, origin, |at| chrome.shows(at), batch);
        self.update_beneath();
    }

    /// Updates the chrome layer's record of underlying placeholder surfaces so cleared chrome
    /// cells restore placeholders instead of spaces.
    fn update_beneath(&mut self) {
        let beneath = self
            .surfaces
            .iter()
            .filter(|surface| {
                surface.presenter.shows_text()
                    && !surface.ended
                    && matches!(
                        surface.mode,
                        DisplayMode::Fullscreen { .. } | DisplayMode::Region(_)
                    )
            })
            .filter_map(|surface| {
                let writer = surface.placeholder_writer()?;
                Some((surface.presenter.geometry().rect(), writer))
            })
            .collect();
        self.chrome.set_beneath(beneath);
    }

    /// Returns the Unicode placeholder text (rows separated by `\r\n`) for a
    /// [`DisplayMode::Embedded`] surface, or `None` for other display modes.
    ///
    /// Print this text into your TUI layout to display the embedded surface.
    #[must_use]
    pub fn placeholder_text(&self, id: SurfaceId) -> Option<String> {
        let surface = self.surface(id)?;
        let DisplayMode::Embedded { .. } = surface.mode else {
            return None;
        };
        let writer = surface.placeholder_writer()?;
        let mut text = Vec::new();
        writer.write_rows(b"\r\n", &mut text);
        String::from_utf8(text).ok()
    }

    /// Returns the cell rectangle covered by surface `id` on the terminal grid.
    ///
    /// Pixel `(0, 0)` of the surface aligns with the top-left corner of `(rect.col, rect.row)`.
    /// Given a cell's pixel size from [`App::cell_size`], cell `(col, row)` starts at
    /// `((col - rect.col) × width, (row - rect.row) × height)` within the surface.
    #[must_use]
    pub fn surface_cells(&self, id: SurfaceId) -> Option<CellRect> {
        self.surface(id)
            .map(|surface| surface.presenter.geometry().rect())
    }

    /// Returns the current size of surface `id` in device pixels.
    #[must_use]
    pub fn surface_size(&self, id: SurfaceId) -> Option<PixelSize> {
        self.surface(id)
            .map(|surface| surface.presenter.geometry().size())
    }

    /// Returns frame performance metrics for surface `id`.
    #[must_use]
    pub fn metrics(&self, id: SurfaceId) -> Option<&Metrics> {
        self.surface(id).map(|surface| &surface.metrics)
    }

    /// Shows or hides the performance HUD overlay.
    ///
    /// Renders in the bottom status row of the first fullscreen surface with `chrome_rows > 0`,
    /// or as a floating bubble when a toolbar is active. Has no effect if neither is present.
    pub fn set_hud(&mut self, shown: bool) {
        let shown = shown && self.hud_surface().is_some();
        if shown == self.hud.is_shown() {
            return;
        }
        self.hud.set_shown(shown, Instant::now());
        if !shown {
            self.chrome.set_hud(None);
        }
    }

    /// Returns `true` if the performance HUD is currently visible.
    #[must_use]
    pub fn hud_shown(&self) -> bool {
        self.hud.is_shown()
    }

    /// Sets the left-aligned text shown in the bottom status row.
    ///
    /// Control characters are replaced with `?` and long text is truncated to fit.
    pub fn set_status(&mut self, text: &str) {
        self.chrome.set_status(text);
    }

    /// Displays a transient notice for a few seconds in the status row (or as a floating bubble
    /// beneath the toolbar when no status row is present).
    pub fn notice(&mut self, text: &str) {
        self.chrome.notice(text, Instant::now());
    }

    /// Opens an inline text prompt in the status row with `label` and pre-selected `text`.
    ///
    /// The prompt captures keyboard and paste input until submitted or canceled, reporting the
    /// result via [`Event::Prompt`]. Returns `false` if no status row is available.
    pub fn prompt(&mut self, label: &str, text: &str) -> bool {
        if self.status_row().is_none() {
            return false;
        }
        self.chrome.open_prompt(label, text);
        true
    }

    /// Configures or removes the top browser-style toolbar on the alternate screen.
    ///
    /// Fullscreen surfaces are laid out below the toolbar row, and user interactions arrive as
    /// [`Event::Toolbar`]. While the address field has focus, editing keys go to the toolbar and
    /// application shortcuts still pass through. When no bottom status row is reserved, notices,
    /// link previews, tooltips, and the HUD appear as floating bubbles over content.
    ///
    /// # Errors
    ///
    /// Returns an error if re-laying out surfaces or writing to the terminal fails.
    pub fn set_toolbar(&mut self, toolbar: Option<&Toolbar>) -> Result<(), AppError> {
        let rows = self.chrome.toolbar_rows();
        let had = self.chrome.has_keyboard();
        self.chrome.set_toolbar(toolbar);
        self.follow_keyboard(had);
        if self.chrome.toolbar_rows() != rows {
            self.relayout(0)?;
        }
        Ok(())
    }

    /// Focuses the toolbar's address bar and selects its text. Returns `false` if no toolbar is
    /// currently visible.
    pub fn focus_address(&mut self) -> bool {
        let had = self.chrome.has_keyboard();
        let focused = self.chrome.focus_address();
        self.follow_keyboard(had);
        focused
    }

    /// Synchronizes surface held-key state and renderer focus when chrome gains or releases
    /// keyboard focus.
    fn follow_keyboard(&mut self, had: bool) {
        let has = self.chrome.has_keyboard();
        if has == had {
            return;
        }
        if has {
            // Release held keys in content without clearing any ongoing toolbar click/drag.
            self.router.release_all(&mut self.routed);
            self.deliver();
        }
        self.update_activity();
    }

    /// Returns `(status_row_index, surface_index)` for the first active fullscreen surface with
    /// reserved chrome rows.
    fn status_row(&self) -> Option<(u16, usize)> {
        let index = self.surfaces.iter().position(|surface| {
            matches!(surface.mode, DisplayMode::Fullscreen { chrome_rows } if chrome_rows > 0)
                && !surface.ended
        })?;
        Some((self.grid.rows.checked_sub(1)?, index))
    }

    /// Returns the surface index the HUD tracks (the status-row surface, or the first fullscreen
    /// surface when displaying the HUD as a bubble under a toolbar).
    fn hud_surface(&self) -> Option<usize> {
        self.status_row().map(|(_, index)| index).or_else(|| {
            let toolbar = self.chrome.toolbar_rows() > 0;
            self.surfaces.iter().position(|surface| {
                toolbar && matches!(surface.mode, DisplayMode::Fullscreen { .. }) && !surface.ended
            })
        })
    }

    fn update_chrome(&mut self, now: Instant) -> Result<(), AppError> {
        self.chrome.on_deadline(now);
        self.chrome
            .set_status_row(self.status_row().map(|(row, _)| row));
        self.chrome.set_toolbar_shown(self.alternate);
        self.update_toolbar()?;
        let Some(index) = self.hud_surface() else {
            if self.hud.is_shown() {
                self.hud.set_shown(false, now);
                self.chrome.set_hud(None);
            }
            return Ok(());
        };
        if self.hud.next_draw().is_some_and(|due| due <= now) {
            let surface = &self.surfaces[index];
            let summary = surface.metrics.summary(now, hud::WINDOW);
            let status = Status {
                in_flight: surface.presenter.in_flight(),
                credits: surface.presenter.credits(),
                transport: surface.metrics.transport(),
            };
            let line = self.hud.line(&summary, status, now);
            self.chrome.set_hud(Some(line));
        }
        Ok(())
    }

    /// Manages the internal top-row surface holding the rasterized toolbar bitmap.
    fn update_toolbar(&mut self) -> Result<(), AppError> {
        let wanted = self.chrome.toolbar_rows() > 0 && self.alternate;
        let index = self
            .surfaces
            .iter()
            .position(|surface| surface.id == TOOLBAR);
        match index {
            Some(index) if self.surfaces[index].ended => {
                // Remove the ended toolbar surface once its final in-flight frames are acked.
                if self.surfaces[index].presenter.in_flight() == 0 {
                    let mut surface = self.surfaces.remove(index);
                    self.finish(&mut surface);
                    self.update_beneath();
                }
                return Ok(());
            }
            Some(index) if !wanted => return self.write_end(index),
            Some(_) => {}
            None if wanted => self.place_toolbar()?,
            None => return Ok(()),
        }
        if let Some(cell) = self.cell
            && let Some(picture) = self.chrome.paint_toolbar(cell)
        {
            self.submit_frame(TOOLBAR, FrameHandle::owned(picture));
        }
        Ok(())
    }

    /// Creates the internal toolbar bitmap surface at index 0 so its bitmap presents in the same
    /// synchronized batch as the toolbar text cells.
    fn place_toolbar(&mut self) -> Result<(), AppError> {
        let Some(cell) = self.cell else {
            return Ok(());
        };
        // Clamped automatically to the current grid width on creation and resize.
        let mode = DisplayMode::Region(CellRect::new(
            CellPos::new(0, 0),
            GridSize::new(u16::MAX, self.chrome.toolbar_rows()),
        ));
        let Some(rect) = surface::cells(mode, self.grid, 0, 0) else {
            return Ok(());
        };
        let options = SurfaceOptions::still().z_index(TOOLBAR_Z);
        let surface = self.new_surface(TOOLBAR, mode, options, Geometry::of(rect, cell), None);
        self.surfaces.insert(0, surface);
        self.chrome.repaint_toolbar();
        self.write_placeholders(0)?;
        Ok(())
    }

    fn write_chrome(&mut self) -> Result<(), AppError> {
        let mut batch = self.batch();
        let synchronized = self.synchronized();
        if synchronized {
            sequence::begin_synchronized_update(&mut batch);
        }
        if !self.chrome.write(&mut batch) {
            self.terminal_mut().recycle(batch);
            return Ok(());
        }
        if synchronized {
            sequence::end_synchronized_update(&mut batch);
        }
        self.submit(batch)
    }

    fn synchronized(&self) -> bool {
        self.capabilities().supports(DecMode::SYNCHRONIZED_OUTPUT)
    }

    fn surface(&self, id: SurfaceId) -> Option<&Surface> {
        self.surfaces.iter().find(|surface| surface.id == id)
    }

    fn renderer_mut(&mut self, id: SurfaceId) -> Option<&mut Box<dyn Renderer>> {
        self.surface_mut(id).ok()?.renderer.as_mut()
    }

    fn surface_mut(&mut self, id: SurfaceId) -> Result<&mut Surface, AppError> {
        self.surfaces
            .iter_mut()
            .find(|surface| surface.id == id)
            .ok_or(AppError::NoSurface(id))
    }

    /// Advances the runtime event loop until an [`Event`] is ready, the session ends, or
    /// `deadline` elapses.
    ///
    /// While running, `next` paces and presents frames, matches terminal fences, handles resizes,
    /// updates chrome, and processes built-in shortcuts.
    ///
    /// # Errors
    ///
    /// Returns an error if writing to the terminal or presenting a frame fails.
    pub fn next(&mut self, deadline: Option<Instant>) -> Result<Step, AppError> {
        loop {
            // Deliver events that arrived before shutdown ahead of `Step::Exit`.
            if let Some(event) = self.events.pop_front() {
                return Ok(Step::Event(event));
            }
            if let Some(exit) = &self.exit {
                return Ok(Step::Exit(exit.clone()));
            }
            let now = Instant::now();
            for surface in &mut self.surfaces {
                surface.presenter.on_deadline(now);
            }
            self.on_deadlines(now);
            self.pump(now)?;
            self.offer_redraws(now);
            if !self.events.is_empty() || self.exit.is_some() {
                continue;
            }
            if deadline.is_some_and(|deadline| now >= deadline) {
                return Ok(Step::Timeout);
            }
            let wake = [deadline, self.next_deadline(now)]
                .into_iter()
                .flatten()
                .min();
            let event = match wake {
                Some(wake) => self
                    .receiver
                    .recv_timeout(wake.saturating_duration_since(now))
                    .ok(),
                None => self.receiver.recv().ok(),
            };
            if let Some(event) = event {
                self.handle(event)?;
                // Drain queued events in a batch so frame coalescing picks the latest frame.
                for _ in 0..DRAIN_LEN {
                    let Ok(event) = self.receiver.try_recv() else {
                        break;
                    };
                    self.handle(event)?;
                }
            }
        }
    }

    /// Waits up to `timeout` for all pending frames across all surfaces to be sent and
    /// acknowledged by the terminal.
    ///
    /// Continues flushing even if a quit shortcut or signal has already arrived. Returns `true`
    /// if everything drained before `timeout`.
    ///
    /// # Errors
    ///
    /// Returns an error if writing to the terminal or presenting a frame fails.
    pub fn flush(&mut self, timeout: Duration) -> Result<bool, AppError> {
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            for surface in &mut self.surfaces {
                surface.presenter.on_deadline(now);
            }
            self.pump(now)?;
            if self.is_idle() {
                return Ok(true);
            }
            if now >= deadline {
                return Ok(false);
            }
            let wake = self
                .next_deadline(now)
                .map_or(deadline, |wake| wake.min(deadline));
            if let Ok(event) = self
                .receiver
                .recv_timeout(wake.saturating_duration_since(now))
            {
                self.handle(event)?;
            }
        }
    }

    fn is_idle(&self) -> bool {
        self.outbox.is_empty()
            && self.fences.is_empty()
            && self.surfaces.iter().all(|surface| {
                surface.ended || !surface.presenter.has_work() || !self.window.visible
            })
    }

    /// Computes the earliest timer wakeup across frame pacing, fences, HUD, notices, copy
    /// timeouts, and resize cursor queries. Skips visual timers while the window is hidden to
    /// avoid spinning.
    fn next_deadline(&self, now: Instant) -> Option<Instant> {
        let visible = self.window.visible;
        self.surfaces
            .iter()
            .flat_map(|surface| {
                let present = (visible && !surface.ended && self.placed(surface))
                    .then(|| surface.presenter.next_present(now))
                    .flatten();
                [present, surface.presenter.fence_deadline()]
            })
            .flatten()
            .chain(visible.then(|| self.hud.next_draw()).flatten())
            .chain(visible.then(|| self.chrome.next_deadline()).flatten())
            .chain(visible.then(|| self.chrome_wait(now)).flatten())
            .chain(visible.then(|| self.next_redraw(now)).flatten())
            .chain(self.copying.map(|(_, until)| until))
            .chain(self.cursor_queries.iter().filter_map(|query| match query {
                CursorQuery::Anchor(until) => Some(*until),
                CursorQuery::Room | CursorQuery::Abandoned => None,
            }))
            .min()
    }

    /// Allows small-change overlay images on terminals that cannot edit images in place, unless an
    /// overlay could slip between this surface and overlapping surfaces or custom-stacked content.
    fn update_overlays(&mut self) {
        for index in 0..self.surfaces.len() {
            let surface = &self.surfaces[index];
            let mut others = self.surfaces.iter().filter(|other| {
                other.id != surface.id
                    && !other.ended
                    && !matches!(other.mode, DisplayMode::Embedded { .. })
            });
            let alone = others.all(|other| !surface.pixel_rect().intersects(other.pixel_rect()));
            let stacking = surface.options.z_index;
            let usual = stacking.is_none_or(|z_index| z_index == BEHIND_TEXT);
            self.surfaces[index]
                .presenter
                .allow_overlays(usual && alone);
        }
    }

    fn on_deadlines(&mut self, now: Instant) {
        if self.copying.is_some_and(|(_, until)| until <= now) {
            self.copying = None;
            self.notice("Not copied: timed out waiting for selection");
        }
        for query in &mut self.cursor_queries {
            if matches!(query, CursorQuery::Anchor(until) if *until <= now) {
                warn!("terminal did not report cursor position after resize");
                *query = CursorQuery::Abandoned;
            }
        }
    }

    fn pump(&mut self, now: Instant) -> Result<(), AppError> {
        if !self.window.visible {
            return Ok(());
        }
        self.update_chrome(now)?;
        self.update_overlays();
        // Bundle chrome cell updates with the first due surface frame in one synchronized update.
        // Updates made before a frame was submitted wait briefly for that frame so text and pixels
        // land together.
        let mut chrome = self.chrome.is_stale() && self.chrome_wait(now).is_none();
        let mut encoded = false;
        for index in 0..self.surfaces.len() {
            if !self.placed(&self.surfaces[index]) {
                continue;
            }
            let surface = &mut self.surfaces[index];
            let due = surface
                .presenter
                .next_present(now)
                .is_some_and(|at| at <= now);
            if surface.ended || !due {
                continue;
            }
            let len = surface.presenter.batch_len();
            if len > surface.stocked {
                self.stock_batches();
            }
            let mut batch = self.terminal_mut().batch_for(len);
            let synchronized = chrome && self.synchronized();
            if chrome {
                if synchronized {
                    sequence::begin_synchronized_update(&mut batch);
                }
                self.chrome.write(&mut batch);
            }
            let surface = &mut self.surfaces[index];
            let started = Instant::now();
            let sent = surface.presenter.present(&mut batch, now)?;
            surface.carries_chrome = None;
            if chrome {
                chrome = false;
                if synchronized {
                    sequence::end_synchronized_update(&mut batch);
                }
            }
            let Some(sent) = sent else {
                if batch.is_empty() {
                    self.terminal_mut().recycle(batch);
                } else {
                    self.submit(batch)?;
                }
                continue;
            };
            let record = FrameRecord {
                seq: sent.seq,
                sent_at: now,
                encode: started.elapsed(),
                bytes: sent.bytes,
                payload: sent.payload,
                pixels: sent.pixels,
                scale: sent.scale,
                strategy: sent.strategy,
                rtt: None,
                rejected: false,
            };
            surface.metrics.record(record);
            if let Some(trace) = &mut self.trace {
                trace.present(surface.id.0, &record);
            }
            // Restore the cursor below direct-placed inline surfaces so resize reflow queries
            // find it there.
            if let DisplayMode::Inline { .. } = surface.mode
                && !surface.presenter.shows_text()
            {
                sequence::cursor_to(&mut batch, 0, surface.presenter.geometry().row_below());
            }
            let id = surface.id;
            self.rename_placeholders(index, &mut batch);
            let fence = fence(&mut self.fences, &mut batch, id, &sent, self.framing);
            self.submit_carrying(batch, fence)?;
            let submitted = Instant::now();
            self.surfaces[index]
                .presenter
                .on_submitted(sent.seq, submitted);
            encoded = true;
        }
        if encoded {
            let busy = now.elapsed();
            for surface in &mut self.surfaces {
                surface.presenter.on_busy(busy);
            }
        }
        if chrome {
            self.write_chrome()?;
        }
        Ok(())
    }

    /// Returns the deadline for chrome updates waiting on a pending frame (at most [`CHROME_WAIT`]
    /// after submission), so cells and pixels land in one synchronized update.
    fn chrome_wait(&self, now: Instant) -> Option<Instant> {
        self.surfaces
            .iter()
            .filter(|surface| {
                !surface.ended
                    && self.placed(surface)
                    && surface.presenter.has_pending()
                    && surface
                        .presenter
                        .next_present(now)
                        .is_none_or(|at| at > now)
            })
            .filter_map(|surface| surface.carries_chrome)
            .map(|since| since + CHROME_WAIT)
            .filter(|&until| until > now)
            .min()
    }

    /// Target interval between [`Event::Redraw`] events for a surface, preventing a busy loop
    /// when an app skips presenting frames.
    fn redraw_interval(&self) -> Duration {
        frame_interval(self.options.max_fps)
    }

    /// Returns the earliest time a paced [`Event::Redraw`] will become due.
    fn next_redraw(&self, now: Instant) -> Option<Instant> {
        let interval = self.redraw_interval();
        self.surfaces
            .iter()
            .filter(|surface| surface.redraw && !surface.ended && !surface.presenter.has_pending())
            .filter_map(|surface| surface.last_redraw.map(|last| last + interval))
            .filter(|&due| due > now)
            .min()
    }

    /// Queues [`Event::Redraw`] for each surface ready for another frame.
    fn offer_redraws(&mut self, now: Instant) {
        if !self.window.visible {
            return;
        }
        let interval = self.redraw_interval();
        for surface in &mut self.surfaces {
            let paced = surface
                .last_redraw
                .is_none_or(|last| now >= last + interval);
            if surface.redraw && !surface.ended && !surface.presenter.has_pending() && paced {
                surface.redraw = false;
                surface.last_redraw = Some(next_slot(surface.last_redraw, interval, now));
                self.events.push_back(Event::Redraw(surface.id));
            }
        }
    }

    fn batch(&mut self) -> Batch {
        self.terminal_mut().batch()
    }

    /// Allocates output buffers and in-flight frame queues up front for all active surfaces, so
    /// sending frames later allocates nothing.
    fn stock_batches(&mut self) {
        let mut needs: Vec<(usize, usize, usize)> = self
            .surfaces
            .iter()
            .filter(|surface| !surface.ended)
            .map(|surface| {
                let presenter = &surface.presenter;
                (
                    presenter.batch_len(),
                    presenter.max_queued(),
                    presenter.max_in_flight(),
                )
            })
            .collect();
        // Reserve largest buffers first so they can also satisfy smaller surfaces.
        needs.sort_unstable_by_key(|&(len, ..)| Reverse(len));
        let terminal = self.terminal_mut();
        let (mut queued, mut in_flight) = (0, 0);
        for (len, most_queued, most_in_flight) in needs {
            queued += most_queued;
            in_flight += most_in_flight;
            terminal.reserve_batches(queued, len);
        }
        // Over a link, the terminal answers each frame twice: once when it reaches the frame and
        // once when it is done with it, so the queue needs room for twice as many entries.
        self.fences.reserve(in_flight * 2);
        self.unwritten.reserve(queued);
        self.outbox.reserve(queued);
        for surface in &mut self.surfaces {
            surface.stocked = surface.presenter.batch_len();
        }
    }

    fn submit(&mut self, batch: Batch) -> Result<(), AppError> {
        self.submit_carrying(batch, None)
    }

    fn submit_carrying(&mut self, batch: Batch, fence: Option<Fence>) -> Result<(), AppError> {
        self.outbox.push_back((batch, fence));
        self.retry_outbox()
    }

    /// Marks fences up to `written` as written so their RTT and timeout clocks start now.
    fn on_written(&mut self, written: BatchId, now: Instant) {
        while let Some(&(id, fence)) = self.unwritten.front() {
            if id > written {
                break;
            }
            self.unwritten.pop_front();
            if let Fence::Frame(surface, seq) = fence
                && let Ok(surface) = self.surface_mut(surface)
            {
                surface.presenter.on_written(seq, now);
            }
        }
    }

    fn is_written(&self, fence: Fence) -> bool {
        !self
            .outbox
            .iter()
            .any(|(_, waiting)| *waiting == Some(fence))
            && !self.unwritten.iter().any(|(_, waiting)| *waiting == fence)
    }

    /// Submits queued outbox batches to the writer thread until the queue is full or empty.
    fn retry_outbox(&mut self) -> Result<(), AppError> {
        while let Some((batch, fence)) = self.outbox.pop_front() {
            match self.terminal_mut().try_submit(batch) {
                Ok(id) => {
                    if let Some(fence) = fence {
                        self.unwritten.push_back((id, fence));
                    }
                }
                Err(TrySubmitError::Full(batch)) => {
                    self.outbox.push_front((batch, fence));
                    break;
                }
                Err(TrySubmitError::Write(error)) => return Err(AppError::Write(error)),
                Err(other) => {
                    return Err(AppError::Io {
                        action: "write to terminal",
                        source: io::Error::other(other.to_string()),
                    });
                }
            }
        }
        Ok(())
    }

    /// Blocks until every queued outbox batch is handed to the writer thread (used before mode
    /// changes or shutdown).
    fn drain_outbox(&mut self) -> Result<(), AppError> {
        while let Some((batch, fence)) = self.outbox.pop_front() {
            let id = self.terminal_mut().submit(batch).map_err(AppError::Write)?;
            if let Some(fence) = fence {
                self.unwritten.push_back((id, fence));
            }
        }
        Ok(())
    }

    fn handle(&mut self, event: EngineEvent) -> Result<(), AppError> {
        match event {
            EngineEvent::Term(event, at) => self.handle_term(event, at),
            EngineEvent::Renderer(id, generation, event) => {
                // Drop stale events from renderers that have already been replaced.
                if self
                    .surface(id)
                    .is_some_and(|surface| surface.renderer_generation == generation)
                {
                    self.handle_renderer(id, event);
                }
                Ok(())
            }
            EngineEvent::Detached(id, event) => {
                self.events.push_back(Event::Renderer(id, event));
                Ok(())
            }
        }
    }

    fn handle_term(&mut self, event: TermEvent, now: Instant) -> Result<(), AppError> {
        match event {
            TermEvent::Key(key) => self.handle_key(key)?,
            TermEvent::Mouse(mouse) => self.handle_mouse(mouse, now),
            TermEvent::Paste(text) if self.chrome.paste(&text) => {}
            TermEvent::Paste(text) => match self.router.focus() {
                Some(id) => {
                    self.routed
                        .push(Routed::Surface(id, InputEvent::Text(text)));
                    self.deliver();
                }
                None => self.events.push_back(Event::Paste(text)),
            },
            TermEvent::Focus(focused) => {
                if !focused {
                    // Release held keys/buttons since terminals don't report releases while unfocused.
                    self.release_held();
                }
                self.window.focused = focused;
                self.update_activity();
                self.events.push_back(Event::Focus(focused));
            }
            TermEvent::Visible(visible) => {
                self.window.visible = visible;
                self.update_activity();
            }
            TermEvent::Resize(size) => self.resize(size)?,
            TermEvent::Reply(reply) => self.handle_reply(reply, now),
            TermEvent::Signal(signal) if signal.is_termination() => {
                self.exit = Some(Exit::Signal(signal));
            }
            TermEvent::Signal(_) => {
                // Resumed from SIGCONT: refresh window size and repaint everything in case the
                // shell overwrote the screen.
                if let Ok(size) = self.terminal().window_size() {
                    self.resize(size)?;
                }
                self.redraw_all(false);
            }
            TermEvent::Written(id) => {
                self.on_written(id, now);
                self.retry_outbox()?;
            }
            TermEvent::InputEnded(_) => self.exit = Some(Exit::InputEnded),
            TermEvent::OutputFailed(error) => {
                return Err(AppError::Write(WriteError::Failed(error)));
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_key(&mut self, key: KeyEvent) -> Result<(), AppError> {
        let had = self.chrome.has_keyboard();
        let shortcuts = &self.options.shortcuts;
        let pressed = |chord: &KeyChord| chord.matches(&key);
        let quit = shortcuts.quit.iter().any(pressed);
        let hud = shortcuts.hud.as_ref().is_some_and(pressed);
        let suspend = shortcuts.suspend.as_ref().is_some_and(pressed);
        let address = shortcuts.address.iter().any(pressed);
        let copy = shortcuts.copy.as_ref().is_some_and(pressed);
        let claimed = shortcuts.application.iter().any(pressed);
        if quit {
            self.exit = Some(Exit::Quit);
        } else if hud {
            self.set_hud(!self.hud.is_shown());
        } else if suspend {
            self.suspend()?;
        } else if address && !self.chrome.is_modal() && self.focus_address() {
            // Focus moved to the address field.
        } else if let Some(answer) = self.chrome.key(&key) {
            // Active chrome widgets consume keys (including copy); unhandled keys in the toolbar
            // still trigger application-claimed shortcuts.
            if answer == Answer::Passed && claimed {
                self.events.push_back(Event::Key(key));
            }
            self.answer(answer);
            self.follow_keyboard(had);
        } else if copy {
            self.copy();
        } else {
            let releases = (self.alternate || self.interactive)
                && self.capabilities().keyboard.is_some_and(|keyboard| {
                    keyboard.supported.contains(KeyboardFlags::REPORT_EVENTS)
                });
            self.router.key(key, claimed, releases, &mut self.routed);
            self.deliver();
        }
        Ok(())
    }

    fn handle_mouse(&mut self, mouse: MouseEvent, now: Instant) {
        let Some(cell) = self.cell else {
            self.events.push_back(Event::Mouse(mouse));
            return;
        };
        let at = router::position(mouse.position, cell);
        self.pointer = Some(at);
        self.chrome.set_pointer(self.cell_at(at));
        if self.chrome.is_modal() {
            let action = match mouse.kind {
                MouseKind::Press(_) => Some(Pointer::Press),
                MouseKind::Release(_) => Some(Pointer::Release),
                MouseKind::Move(_) => Some(Pointer::Move),
                MouseKind::Scroll(ScrollDirection::Up) => Some(Pointer::Scroll(-1)),
                MouseKind::Scroll(ScrollDirection::Down) => Some(Pointer::Scroll(1)),
                _ => None,
            };
            if let Some(action) = action {
                let answer = self.chrome.pointer(self.cell_at(at), action);
                self.answer(answer);
            }
            self.update_pointer_shape();
            return;
        }
        // Route row-0 and captured toolbar events to the toolbar unless a content drag is active.
        let had = self.chrome.has_keyboard();
        let ratio = self.device_pixel_ratio();
        #[expect(clippy::cast_precision_loss, reason = "screen coordinates fit in f32")]
        let spot = Spot {
            pixels: at,
            cell: self.cell_at(at),
            col: at.0 as f32 / cell.width_px.max(1) as f32,
        };
        if self.router.dragging() {
            self.chrome.toolbar_pointer_left();
        } else if let Some(answer) = self.chrome.toolbar_mouse(&mouse, spot, ratio, now) {
            self.router.leave(&mut self.routed);
            self.deliver();
            self.answer(answer);
            self.follow_keyboard(had);
            self.update_pointer_shape();
            return;
        }
        self.follow_keyboard(had);
        let focus = self.router.focus();
        let targets: Vec<Target> = self
            .surfaces
            .iter()
            .filter(|surface| surface.takes_input())
            .map(|surface| Target {
                id: surface.id,
                rect: surface.pixel_rect(),
            })
            .collect();
        self.router
            .mouse(mouse, cell, &targets, ratio, now, &mut self.routed);
        self.deliver();
        if self.router.focus() != focus {
            self.update_activity();
        }
        self.update_pointer_shape();
    }

    fn cell_at(&self, (x, y): (i64, i64)) -> Option<CellPos> {
        let cell = self.cell?;
        let col = u16::try_from(x.div_euclid(i64::from(cell.width_px.max(1)))).ok()?;
        let row = u16::try_from(y.div_euclid(i64::from(cell.height_px.max(1)))).ok()?;
        (col < self.grid.cols && row < self.grid.rows).then_some(CellPos::new(col, row))
    }

    /// Updates the terminal's OSC 22 pointer shape when the effective cursor under the pointer
    /// changes.
    fn update_pointer_shape(&mut self) {
        if !(self.interactive && self.options.mouse) {
            return;
        }
        let modal = self.chrome.is_modal();
        let toolbar = (!modal && !self.router.dragging())
            .then(|| {
                let cell = self.pointer.and_then(|at| self.cell_at(at));
                self.chrome.toolbar_pointer_shape(cell)
            })
            .flatten();
        let shape = match (toolbar, self.router.pointer_surface()) {
            (Some(shape), _) => shape,
            (None, Some(id)) if !modal => self
                .surface(id)
                .map_or(PointerShape::Default, |surface| surface.pointer_shape),
            _ => PointerShape::Default,
        };
        if self.shape == shape {
            return;
        }
        self.shape = shape;
        let name = self.capabilities().pointer_name(shape);
        let mut batch = self.batch();
        self.framing.write(&mut batch, |out| {
            sequence::pointer_shape(out, name);
        });
        if let Err(error) = self.submit(batch) {
            warn!("failed to update pointer shape: {error}");
        }
    }

    fn answer(&mut self, answer: Answer) {
        let (id, command) = match answer {
            Answer::Nothing | Answer::Passed => return,
            Answer::Prompt(line) => {
                self.events.push_back(Event::Prompt(line));
                return;
            }
            Answer::Toolbar(action) => {
                self.events.push_back(Event::Toolbar(action));
                return;
            }
            Answer::Copy(text) => {
                self.copy_to_clipboard(&text);
                return;
            }
            Answer::Dialog(id, answer) => (id, Command::CloseDialog(answer)),
            Answer::Menu(id, choice) => (id, Command::CloseMenu(choice)),
        };
        if let Some(renderer) = self.renderer_mut(id)
            && let Err(error) = renderer.command(command)
        {
            warn!("{id}: renderer rejected command: {error}");
        }
        self.update_pointer_shape();
    }

    /// Requests the current selection from the focused surface's renderer; falls back to quitting
    /// if no focused renderer supports selection reporting.
    fn copy(&mut self) {
        let focus = self.router.focus();
        let asked = focus.filter(|&id| {
            self.renderer_mut(id)
                .is_some_and(|renderer| renderer.command(Command::ReportSelection).is_ok())
        });
        match asked.and_then(|id| self.surface_mut(id).ok()) {
            Some(surface) => {
                surface.selections_asked += 1;
                self.copying = Some((surface.id, Instant::now() + COPY_TIMEOUT));
            }
            None => self.exit = Some(Exit::Quit),
        }
    }

    /// Writes `text` to the system clipboard via OSC 52 and shows a confirmation notice.
    fn copy_to_clipboard(&mut self, text: &str) {
        if text.len() > MAX_CLIPBOARD {
            self.notice(&format!(
                "Not copied: {} KiB exceeds clipboard limit",
                text.len() / 1024
            ));
            return;
        }
        let mut batch = self.batch();
        self.framing
            .write(&mut batch, |out| sequence::copy_to_clipboard(out, text));
        if let Err(error) = self.submit(batch) {
            warn!("failed to write to clipboard: {error}");
            return;
        }
        let characters = text.chars().count();
        let plural = if characters == 1 { "" } else { "s" };
        self.notice(&format!("Copied {characters} character{plural}"));
    }

    fn deliver(&mut self) {
        for routed in self.routed.drain(..) {
            let (id, input) = match routed {
                Routed::Surface(id, input) => (id, input),
                Routed::Mouse(mouse) => {
                    self.events.push_back(Event::Mouse(mouse));
                    continue;
                }
                Routed::Key(key) => {
                    self.events.push_back(Event::Key(key));
                    continue;
                }
            };
            let Some(surface) = self.surfaces.iter_mut().find(|surface| surface.id == id) else {
                continue;
            };
            match surface.renderer.as_mut() {
                Some(renderer) => {
                    if let Err(error) = renderer.input(input) {
                        debug!("{id}: renderer rejected input: {error}");
                    }
                }
                None => self.events.push_back(Event::Input(id, input)),
            }
        }
    }

    fn handle_reply(&mut self, reply: Reply, now: Instant) {
        match reply {
            Reply::DeviceAttributes(_) => match self.fences.pop_front() {
                Some(Fence::Frame(id, seq)) => {
                    if let Ok(surface) = self.surface_mut(id)
                        && let Some(rtt) = surface.presenter.on_fence(seq, now)
                    {
                        surface.metrics.answered(seq, rtt);
                        if let Some(trace) = &mut self.trace {
                            trace.flight(id.0, seq, now.checked_sub(rtt).unwrap_or(now), now);
                        }
                    }
                }
                Some(Fence::Start(id, seq)) => {
                    if let Ok(surface) = self.surface_mut(id) {
                        surface.presenter.on_reached(seq, now);
                    }
                }
                Some(Fence::Orphan | Fence::Image(_)) | None => {}
            },
            Reply::Graphics(reply) if !reply.is_ok() => {
                let owner = reply.image.and_then(|image| {
                    self.surfaces
                        .iter_mut()
                        .find(|surface| surface.presenter.owns(image))
                });
                match owner {
                    Some(surface) => {
                        if let Some(seq) = surface.presenter.on_error(&reply) {
                            surface.metrics.rejected(seq);
                        }
                    }
                    // A refusal for `show_image` arrives before its trailing fence reply.
                    None if reply
                        .image
                        .is_some_and(|image| self.fences.contains(&Fence::Image(image))) =>
                    {
                        self.refused.push(reply);
                    }
                    None => warn!("terminal rejected graphics command: {reply:?}"),
                }
            }
            Reply::CursorPosition { row, .. } => match self.cursor_queries.pop_front() {
                Some(CursorQuery::Anchor(_)) => {
                    if let Err(error) = self.reanchor(row) {
                        warn!("failed to reanchor inline surfaces: {error}");
                    }
                }
                Some(CursorQuery::Abandoned) => {}
                Some(CursorQuery::Room) | None => self.cursor = Some(row),
            },
            Reply::CellPixels { width, height } if width > 0 && height > 0 => {
                self.set_cell(CellSize::new(width, height));
            }
            _ => {}
        }
    }

    fn handle_renderer(&mut self, id: SurfaceId, event: RendererEvent) {
        match event {
            RendererEvent::Frame(frame) => {
                if let Ok(surface) = self.surface_mut(id) {
                    surface.metrics.frame_received();
                }
                self.submit_frame(id, frame);
            }
            RendererEvent::PointerShape(shape) => {
                // Ignore events for surfaces that have already been removed.
                let _ = self.set_pointer_shape(id, shape);
            }
            RendererEvent::Tooltip(tooltip) => self.chrome.set_tooltip(tooltip),
            RendererEvent::Link(link) => self.chrome.set_link(link),
            RendererEvent::Dialog(dialog) => {
                if self.shows_overlays(id) {
                    self.release_held();
                    self.chrome.open_dialog(id, dialog);
                    self.update_pointer_shape();
                } else {
                    debug!(
                        "{id}: dismissed dialog on non-overlay surface: {:?}",
                        dialog.message
                    );
                    self.answer(Answer::Dialog(id, DialogAnswer::Cancel));
                }
            }
            RendererEvent::Menu(menu) => self.open_menu(id, &menu),
            RendererEvent::Selection(text) => {
                // Selection replies arrive FIFO; ignore replies for earlier timed-out requests.
                // An empty selection treats Ctrl+C as a quit shortcut.
                let latest = self.surface_mut(id).is_ok_and(|surface| {
                    surface.selections_asked = surface.selections_asked.saturating_sub(1);
                    surface.selections_asked == 0
                });
                if latest && self.copying.is_some_and(|(asked, _)| asked == id) {
                    self.copying = None;
                    if text.is_empty() {
                        self.exit = Some(Exit::Quit);
                    } else {
                        self.copy_to_clipboard(&text);
                    }
                }
            }
            RendererEvent::Clipboard(text) => self.copy_to_clipboard(&text),
            RendererEvent::Notice(text) => self.notice(&text),
            event => self.events.push_back(Event::Surface(id, event)),
        }
    }

    /// Returns `true` if chrome overlays (dialogs and menus) can be drawn cleanly above surface `id`.
    fn shows_overlays(&self, id: SurfaceId) -> bool {
        self.surface(id).is_some_and(|surface| {
            !surface.ended
                && matches!(surface.mode, DisplayMode::Fullscreen { .. })
                && stacking(surface.mode, surface.options) < BACKGROUNDS
        })
    }

    /// Synthesizes release events for all held keys/buttons and drops toolbar pointer capture.
    fn release_held(&mut self) {
        self.router.release_all(&mut self.routed);
        self.deliver();
        self.chrome.release_pointer();
    }

    fn open_menu(&mut self, id: SurfaceId, menu: &Menu) {
        let place = self
            .surface(id)
            .map(|surface| (surface.pixel_rect(), surface.presenter.geometry().cell));
        let Some((rect, cell)) = place.filter(|_| self.shows_overlays(id)) else {
            debug!("{id}: dismissed menu on non-overlay surface");
            self.answer(Answer::Menu(id, None));
            return;
        };
        let (width, height) = (cell.width_px.max(1), cell.height_px.max(1));
        let x = rect.x + menu.position.x.min(rect.width);
        let y = rect.y + menu.position.y.min(rect.height);
        // Round up vertically so the menu opens below the triggering element's bottom edge.
        let anchor = CellPos::new(
            u16::try_from(x / width).unwrap_or(u16::MAX),
            u16::try_from(y.div_ceil(height)).unwrap_or(u16::MAX),
        );
        let min_cols = u16::try_from(menu.min_width.div_ceil(width)).unwrap_or(u16::MAX);
        self.release_held();
        if let Some(previous) = self.chrome.open_menu(id, menu, anchor, min_cols) {
            self.answer(previous);
        }
        self.update_pointer_shape();
    }

    fn update_activity(&mut self) {
        let focus = self.router.focus();
        let chrome = self.chrome.has_keyboard();
        for surface in &mut self.surfaces {
            let activity = if !self.window.visible {
                Activity::Hidden
            } else if self.window.focused
                && !chrome
                && focus.is_none_or(|focus| focus == surface.id)
            {
                Activity::Focused
            } else {
                Activity::Visible
            };
            if surface.activity == Some(activity) {
                continue;
            }
            let focused = activity == Activity::Focused;
            let was_focused = surface.activity.is_none_or(|was| was == Activity::Focused);
            surface.activity = Some(activity);
            if let Some(renderer) = surface.renderer.as_mut() {
                let _ = renderer.set_activity(activity);
                if focused != was_focused {
                    let _ = renderer.input(InputEvent::Focus(focused));
                }
            }
        }
    }

    /// Re-lays out surfaces after a window resize and refreshes cell dimensions (in case a font
    /// change triggered the resize). Uses `size` when [`Capabilities::cells_from_window`] is true,
    /// or queries the terminal otherwise. Also refreshes iTerm2's display scale for pointer
    /// coordinates and queries cursor position for direct inline surfaces.
    fn resize(&mut self, size: WindowSize) -> Result<(), AppError> {
        let window = size.cell_size();
        let from_window = self.capabilities().cells_from_window();
        let cell = if from_window {
            window.or(self.cell)
        } else {
            self.cell.or(window)
        };
        if size.grid == self.grid && cell == self.cell {
            return Ok(());
        }
        let regrid = self.alternate && size.grid != self.grid;
        self.grid = size.grid;
        self.cell = cell;
        if let Some(closed) = self.chrome.resize(size.grid) {
            self.answer(closed);
        }
        if regrid {
            // The terminal may have shifted or rewrapped the alternate screen. Forget it before
            // relayout so any placeholder rows rewritten during relayout count as known.
            self.chrome.forget_screen();
        }
        self.relayout(0)?;
        let mut batch = self.batch();
        if !from_window {
            sequence::query_cell_pixels(&mut batch);
        }
        if self.capabilities().mouse_point_scale().is_some() {
            sequence::query_cell_points(&mut batch);
        }
        // Reflow may shift direct-placed inline surfaces; query the cursor below them and pause
        // their frame presentation until the reply arrives.
        if self
            .inline_surface()
            .is_some_and(|surface| !surface.presenter.shows_text())
        {
            self.terminal().query_cursor_position(&mut batch);
            self.cursor_queries
                .push_back(CursorQuery::Anchor(Instant::now() + CURSOR_TIMEOUT));
        }
        self.submit(batch)?;
        self.events.push_back(Event::Resized(size.grid));
        Ok(())
    }

    /// Returns `false` for inline surfaces paused while awaiting a post-resize cursor anchor.
    fn placed(&self, surface: &Surface) -> bool {
        !(matches!(surface.mode, DisplayMode::Inline { .. })
            && self
                .cursor_queries
                .iter()
                .any(|query| matches!(query, CursorQuery::Anchor(_))))
    }

    fn inline_surface(&self) -> Option<&Surface> {
        lowest_inline(self.surfaces.iter().filter(|surface| !surface.ended))
    }

    /// Shifts direct-placed inline surfaces to match how far terminal reflow moved the cursor.
    fn reanchor(&mut self, row: u32) -> Result<(), AppError> {
        let Some(surface) = self.inline_surface() else {
            return Ok(());
        };
        let below = surface.presenter.geometry().row_below();
        let shift = i64::from(row) - i64::from(below);
        if shift == 0 {
            return Ok(());
        }
        info!("inline surfaces shifted by {shift} rows after reflow");
        self.relayout(shift)
    }

    fn set_cell(&mut self, cell: CellSize) {
        if self.cell != Some(cell) {
            self.cell = Some(cell);
            if let Err(error) = self.relayout(0) {
                warn!("failed to relayout surfaces after cell size change: {error}");
            }
        }
    }

    fn relayout(&mut self, shift: i64) -> Result<(), AppError> {
        let Some(cell) = self.cell else {
            return Ok(());
        };
        let mut batch = self.batch();
        let mut moved = Vec::new();
        let top = self.chrome.toolbar_rows();
        for index in 0..self.surfaces.len() {
            let surface = &self.surfaces[index];
            // An ended surface already drew its final picture; resizing would delete it.
            if surface.ended {
                continue;
            }
            // Placeholder inline surfaces move automatically with terminal text reflow.
            if surface.presenter.shows_text() && matches!(surface.mode, DisplayMode::Inline { .. })
            {
                continue;
            }
            let old = surface.presenter.geometry();
            let anchor = match surface.mode {
                DisplayMode::Inline { .. } => {
                    let moved = (i64::from(old.origin.row) + shift).max(0);
                    u16::try_from(moved).unwrap_or(u16::MAX)
                }
                _ => old.origin.row,
            };
            let Some(rect) = surface::cells(surface.mode, self.grid, anchor, top) else {
                continue;
            };
            let geometry = Geometry::of(rect, cell);
            if geometry == old {
                continue;
            }
            if (Geometry {
                origin: old.origin,
                ..geometry
            }) == old
            {
                // Position changed without resizing: move the existing placement directly.
                self.surfaces[index]
                    .presenter
                    .move_to(geometry.origin, &mut batch);
                moved.push(index);
                continue;
            }
            let viewport = self.viewport(geometry.size());
            let surface = &mut self.surfaces[index];
            warn_of_quota(surface.id, geometry.size());
            surface
                .presenter
                .resize(geometry, &mut self.ids, &mut batch);
            match surface.renderer.as_mut() {
                Some(renderer) => {
                    if let Err(error) = renderer.set_viewport(viewport) {
                        warn!(
                            "{}: renderer failed to resize viewport: {error}",
                            surface.id
                        );
                    }
                }
                // No attached renderer: ask the app to redraw at the new size.
                None if surface.id != TOOLBAR => surface.redraw = true,
                None => {}
            }
            moved.push(index);
        }
        self.submit(batch)?;
        for index in moved {
            self.write_placeholders(index)?;
        }
        Ok(())
    }

    /// Invalidates cached terminal state and triggers a full redraw (after resume/SIGCONT).
    /// Pass `left = true` if the alternate screen was exited and re-entered.
    fn redraw_all(&mut self, left: bool) {
        for surface in &mut self.surfaces {
            if left && surface.alternate {
                surface.presenter.images_gone();
            } else {
                surface.presenter.forget_images();
            }
        }
        if self.alternate {
            // The shell may have overwritten the alternate screen while suspended.
            self.chrome.forget_screen();
        } else {
            self.chrome.invalidate();
        }
        self.shape = PointerShape::Default;
        self.update_pointer_shape();
        for index in 0..self.surfaces.len() {
            if !matches!(self.surfaces[index].mode, DisplayMode::Inline { .. })
                && let Err(error) = self.write_placeholders(index)
            {
                warn!("failed to rewrite surface placeholders: {error}");
            }
        }
    }

    /// Suspends the process (like Ctrl+Z), restoring the shell and redrawing on resume.
    fn suspend(&mut self) -> Result<(), AppError> {
        self.release_held();
        self.drain_outbox()?;
        self.terminal_mut()
            .suspend()
            .map_err(|source| AppError::Io {
                action: "suspend process",
                source,
            })?;
        if let Ok(size) = self.terminal().window_size() {
            self.resize(size)?;
        }
        self.redraw_all(true);
        Ok(())
    }

    /// Removes surface `id`, stopping its renderer and cleaning up its terminal images.
    ///
    /// Live inline surfaces are consolidated into a single full-resolution image left in the
    /// scrollback with the cursor below it. Waits up to [`Options::flush_timeout()`] for in-flight
    /// frames to complete.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NoSurface`] if `id` does not exist, or an error if writing cleanup
    /// commands fails.
    pub fn remove_surface(&mut self, id: SurfaceId) -> Result<(), AppError> {
        let index = self
            .surfaces
            .iter()
            .position(|surface| surface.id == id)
            .ok_or(AppError::NoSurface(id))?;
        self.write_end(index)?;
        // Wait for in-flight frames even during shutdown so shared-memory/temp-file objects stay
        // alive until the terminal reads them.
        let deadline = Instant::now() + self.options.flush_timeout;
        self.wait_until(deadline, false, |app| {
            app.surfaces[index].presenter.in_flight() == 0
        })?;
        let mut surface = self.surfaces.remove(index);
        self.finish(&mut surface);
        self.router.remove(id);
        self.chrome.forget(id);
        self.update_beneath();
        if self.router.focus().is_none()
            && let Some(next) = self.surfaces.iter().find(|surface| surface.takes_input())
        {
            let next = next.id;
            self.set_focus(Some(next))?;
        }
        self.leave_cursor_below(&[surface])
    }

    /// Emits finalization commands for surface `index` (consolidate for inline and embedded, delete
    /// for fullscreen/region) and stops its renderer.
    fn write_end(&mut self, index: usize) -> Result<(), AppError> {
        let mut batch = self.batch();
        let surface = &mut self.surfaces[index];
        if surface.ended {
            return Ok(());
        }
        surface.ended = true;
        surface.stop_renderer();
        // Inline frames may still be reduced-color or coarse and need a final exact pass.
        // Non-inline embedded surfaces are already exact, and have no fence to signal when the
        // terminal has finished reading another staged frame.
        let inline = surface.presenter.transport() == Transport::Inline;
        match surface.mode {
            DisplayMode::Embedded { .. } if !inline => {}
            DisplayMode::Inline { .. } | DisplayMode::Embedded { .. } => {
                if let Some(sent) = surface.presenter.consolidate(&mut batch, Instant::now())? {
                    let fence = fence(
                        &mut self.fences,
                        &mut batch,
                        surface.id,
                        &sent,
                        self.framing,
                    );
                    return self.submit_carrying(batch, fence);
                }
            }
            DisplayMode::Fullscreen { .. } | DisplayMode::Region(_) => {
                surface.presenter.delete_images(&mut batch);
            }
        }
        self.submit(batch)
    }

    /// Cleans up a surface's transport resources and marks any remaining fences as orphaned.
    fn finish(&mut self, surface: &mut Surface) {
        surface.presenter.finish();
        for fence in &mut self.fences {
            if matches!(fence, Fence::Start(id, _) | Fence::Frame(id, _) if *id == surface.id) {
                *fence = Fence::Orphan;
            }
        }
    }

    /// Positions the cursor on the line below the lowest direct-placed inline surface.
    fn leave_cursor_below(&mut self, surfaces: &[Surface]) -> Result<(), AppError> {
        let Some(row) = lowest_inline(surfaces)
            .filter(|surface| !self.alternate && !surface.presenter.shows_text())
            .map(|surface| surface.presenter.geometry().row_below())
        else {
            return Ok(());
        };
        let mut batch = self.batch();
        sequence::cursor_to(&mut batch, 0, row);
        self.submit(batch)
    }

    /// Tears down all surfaces and cleanly restores the terminal.
    ///
    /// Stops all renderers, flushes in-flight frames, deletes non-scrollback images, disables
    /// active terminal modes, and restores original termios settings.
    ///
    /// # Errors
    ///
    /// Returns an error if final terminal writes or restoring terminal settings fails.
    pub fn close(mut self) -> Result<(), AppError> {
        let ended = self.end_all();
        let closed = match self.terminal.take() {
            Some(terminal) => terminal.close().map_err(|source| AppError::Io {
                action: "restore terminal",
                source,
            }),
            None => Ok(()),
        };
        ended.and(closed)
    }

    fn end_all(&mut self) -> Result<(), AppError> {
        let mut result = Ok(());
        for index in 0..self.surfaces.len() {
            result = result.and(self.write_end(index));
        }
        // Flush queued batches before releasing staged shared-memory/temp-file objects.
        result = result
            .and(self.flush(self.options.flush_timeout).map(|_| ()))
            .and(self.drain_outbox());
        let mut surfaces = std::mem::take(&mut self.surfaces);
        for surface in &mut surfaces {
            self.finish(surface);
        }
        if let Some(trace) = self.trace.take()
            && let Err(error) = trace.finish()
        {
            warn!("failed to finalize trace file: {error}");
        }
        // No more events will be received. Disconnect the channel so a full queue can't block the
        // terminal's input thread from reading the terminal's final reply.
        self.receiver = mpsc::sync_channel(0).1;
        result
            .and(self.leave_cursor_below(&surfaces))
            .and(self.drain_outbox())
    }
}

/// Computes a surface's z-index: explicit override if set, below cell backgrounds for fullscreen
/// surfaces (so chrome overlays render on top), or `0` otherwise.
fn stacking(mode: DisplayMode, options: SurfaceOptions) -> i32 {
    options.z_index.unwrap_or(match mode {
        DisplayMode::Fullscreen { .. } => BEHIND_TEXT,
        _ => 0,
    })
}

/// Purpose of an in-flight cursor-position query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CursorQuery {
    /// Reserving rows for a newly created inline surface.
    Room,
    /// Tracking terminal reflow for inline surfaces after a resize.
    Anchor(Instant),
    /// Timed-out query whose late reply should be ignored.
    Abandoned,
}

/// Writes Unicode placeholder cells for all cells not covered by `covered`.
///
/// Because column diacritics only address the first 297 columns, any uncovered run starting past
/// column 296 cannot encode its starting column and is skipped.
fn write_uncovered(
    writer: &placeholder::Writer,
    origin: CellPos,
    covered: impl Fn(CellPos) -> bool,
    batch: &mut Vec<u8>,
) {
    let shown = |col: u16, row: u16| !covered(CellPos::new(origin.col + col, origin.row + row));
    for row in 0..writer.rows() {
        let mut col = 0;
        while col < writer.cols() {
            let start = col;
            while col < writer.cols() && shown(col, row) {
                col += 1;
            }
            if col > start && start <= placeholder::MAX_DIACRITIC_VALUE {
                sequence::cursor_to(batch, origin.col + start, origin.row + row);
                writer.write_cells(row, start..col, batch);
            }
            while col < writer.cols() && !shown(col, row) {
                col += 1;
            }
        }
    }
}

/// Prints placeholder rows into normal terminal flow starting at column 0 and ending with `\r\n`.
fn print_placeholders(writer: &placeholder::Writer, batch: &mut Vec<u8>) {
    batch.push(b'\r');
    writer.write_rows(b"\r\n", batch);
    batch.extend_from_slice(b"\r\n");
}

fn lowest_inline<'a>(surfaces: impl IntoIterator<Item = &'a Surface>) -> Option<&'a Surface> {
    surfaces
        .into_iter()
        .filter(|surface| matches!(surface.mode, DisplayMode::Inline { .. }))
        .max_by_key(|surface| surface.presenter.geometry().row_below())
}

/// Default per-screen image storage quota in Kitty and Ghostty (320 MB) before older images evict.
const IMAGE_QUOTA: u64 = 320_000_000;

/// Returns estimated double-buffered RGBA byte usage if a surface exceeds 25% of [`IMAGE_QUOTA`].
fn beyond_quota(size: PixelSize) -> Option<u64> {
    let bytes = size.area() * 4 * 2;
    (bytes > IMAGE_QUOTA / 4).then_some(bytes)
}

fn warn_of_quota(id: SurfaceId, size: PixelSize) {
    if let Some(bytes) = beyond_quota(size) {
        warn!(
            "{id}: {size} surface may use ~{} MB of the terminal's {} MB image quota; older \
             images may be evicted",
            bytes / 1_000_000,
            IMAGE_QUOTA / 1_000_000
        );
    }
}

fn fence(
    fences: &mut VecDeque<Fence>,
    batch: &mut Batch,
    id: SurfaceId,
    sent: &Sent,
    framing: Framing,
) -> Option<Fence> {
    if !sent.fenced {
        return None;
    }
    if sent.opened {
        fences.push_back(Fence::Start(id, sent.seq));
    }
    framing.write(batch, sequence::query_device_attributes);
    let fence = Fence::Frame(id, sent.seq);
    fences.push_back(fence);
    Some(fence)
}

#[derive(Debug, Clone, Copy)]
struct Window {
    visible: bool,
    focused: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    Done,
    Expired,
    Ended,
}

impl Drop for App {
    fn drop(&mut self) {
        if self.terminal.is_some() {
            let _ = self.end_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_text_is_written_where_the_chrome_does_not_cover_it() {
        let writer = placeholder::Writer::new(ImageId::new(42).unwrap(), 310, 2).unwrap();
        let origin = CellPos::new(0, 1);
        let written = |covered: &dyn Fn(CellPos) -> bool| {
            let mut batch = Vec::new();
            write_uncovered(&writer, origin, covered, &mut batch);
            batch
        };
        let cells = |row: u16, cols: std::ops::Range<u16>| {
            let mut out = Vec::new();
            sequence::cursor_to(&mut out, cols.start, 1 + row);
            writer.write_cells(row, cols, &mut out);
            out
        };
        // Dialog covering cols 10..20 on row 1 splits the row into two runs.
        let batch = written(&|at: CellPos| at.row == 1 && (10..20).contains(&at.col));
        assert_eq!(
            batch,
            [cells(0, 0..10), cells(0, 20..310), cells(1, 0..310)].concat()
        );
        // Overlay at cols 299..302 drops the trailing run past column 296 (no diacritic).
        let batch = written(&|at: CellPos| at.row == 1 && (299..302).contains(&at.col));
        assert_eq!(batch, [cells(0, 0..299), cells(1, 0..310)].concat());
    }

    #[test]
    fn only_surfaces_that_may_take_a_quarter_of_the_image_storage_are_warned_of() {
        // Retina fullscreen (~46 MB double-buffered) stays under the 80 MB warning threshold.
        assert_eq!(beyond_quota(PixelSize::new(3024, 1890)), None);
        // 8K display (~265 MB double-buffered) triggers the warning.
        assert_eq!(
            beyond_quota(PixelSize::new(7680, 4320)),
            Some(7680 * 4320 * 8)
        );
    }
}
