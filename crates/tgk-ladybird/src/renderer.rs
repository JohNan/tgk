//! Ladybird web page renderer implementation.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use tgk_core::json::Json;
use tgk_core::{
    Activity, Command, DialogAnswer, EventSink, InputEvent, Renderer, RendererError, Viewport,
};

use crate::connection::{self, Outgoing, Spawn};
use crate::discovery::{self, HostLocation};
use crate::error::LadybirdError;
use crate::input;
use crate::protocol::{self, ToHost, Version};
use crate::ring::{BYTES_PER_PIXEL, Ring};
use crate::session::{Session, Shared, clone_error};

/// JavaScript page bridge injected by the host after load (and embedded in `tgk`-generated pages).
pub const BRIDGE: &str = include_str!("../../../assets/templates/bridge.js");

const STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// Double-buffered ring slots: one for the host to write while `tgk` copies the other.
const RING_SLOTS: u32 = 2;

/// Options for locating and launching `tgk-ladybird-host`.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct LadybirdOptions {
    /// Explicit path to `tgk-ladybird-host`; if unset, falls back to `TGK_LADYBIRD_HOST` and then
    /// the bundled runtime.
    pub host: Option<PathBuf>,
    /// File path to append host stdout/stderr to; if unset, output is sent to `/dev/null`.
    pub log: Option<PathBuf>,
    /// Hide viewport scrollbars (useful when capturing static screenshots).
    pub hide_scrollbars: bool,
}

impl LadybirdOptions {
    /// Creates default options: auto-locate the host, discard logs, and show scrollbars.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets an explicit path to the host executable.
    #[must_use]
    pub fn host(mut self, host: Option<PathBuf>) -> Self {
        self.host = host;
        self
    }

    /// Sets a log file for the host's stdout and stderr.
    #[must_use]
    pub fn log(mut self, log: Option<PathBuf>) -> Self {
        self.log = log;
        self
    }

    /// Sets whether viewport scrollbars are hidden.
    #[must_use]
    pub fn hide_scrollbars(mut self, hide: bool) -> Self {
        self.hide_scrollbars = hide;
        self
    }

    /// Launches the host, waits for its hello handshake, and shuts it down to verify availability
    /// and protocol compatibility.
    ///
    /// # Errors
    ///
    /// Returns an error if the host cannot be found, fails to start, times out before saying hello,
    /// or reports an incompatible protocol version.
    pub fn check(&self) -> Result<HostInfo, LadybirdError> {
        let started = Instant::now();
        let (session, location) = self.spawn()?;
        let hello = session.hello()?;
        let started_in = started.elapsed();
        drop(session);
        Ok(HostInfo {
            location,
            protocol: hello.version,
            host_version: hello.host_version,
            ladybird_revision: hello.ladybird_revision,
            started_in,
        })
    }

    pub(crate) fn spawn(&self) -> Result<(Session, HostLocation), LadybirdError> {
        let location = discovery::locate(self.host.as_deref())?;
        let session = Session::spawn(
            &location.path,
            &Spawn {
                log: self.log.clone(),
                hide_scrollbars: self.hide_scrollbars,
            },
        )?;
        Ok((session, location))
    }
}

/// Metadata reported by a working host during [`LadybirdOptions::check`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct HostInfo {
    /// Where the host executable was found.
    pub location: HostLocation,
    /// Wire protocol version reported by the host.
    pub protocol: Version,
    /// `tgk` version the host was built from.
    pub host_version: String,
    /// Ladybird Git revision the host was built against.
    pub ladybird_revision: String,
    /// Time elapsed until the host sent its hello message.
    pub started_in: Duration,
}

/// [`Renderer`] implementation backed by a `tgk-ladybird-host` process.
///
/// [`LadybirdRenderer::new`] spawns the host immediately so Ladybird can boot while the caller
/// finishes setup; [`Renderer::start`] then creates the web view at the requested viewport size.
/// Use [`LadybirdRenderer::page`] to navigate or interact with the page from any thread — calls
/// made before [`Renderer::start`] are queued and delivered once the view exists.
///
/// In addition to rendered frames, the renderer emits [`Loading`](tgk_core::RendererEvent::Loading)
/// as navigation starts and finishes, [`Ready`](tgk_core::RendererEvent::Ready) when the requested
/// page finishes loading, [`Title`](tgk_core::RendererEvent::Title),
/// [`Url`](tgk_core::RendererEvent::Url), [`History`](tgk_core::RendererEvent::History), console
/// output, and page-bridge events (custom messages, [`Page::evaluate`] replies, and
/// [`Rendered`](tgk_core::RendererEvent::Rendered)).
#[derive(Debug)]
pub struct LadybirdRenderer {
    session: Session,
    location: HostLocation,
    page: Page,
    viewport: Option<Viewport>,
    activity: Activity,
    next_generation: u32,
    stopped: bool,
}

impl LadybirdRenderer {
    /// Locates and spawns a `tgk-ladybird-host` process.
    ///
    /// # Errors
    ///
    /// Returns an error if no host can be found or if launching the host fails.
    pub fn new(options: &LadybirdOptions) -> Result<Self, LadybirdError> {
        let (session, location) = options.spawn()?;
        let page = Page {
            shared: Arc::clone(&session.shared),
            outgoing: session.connection.outgoing().cloned(),
            requests: Arc::new(AtomicU64::new(1)),
        };
        Ok(Self {
            session,
            location,
            page,
            viewport: None,
            activity: Activity::Focused,
            next_generation: 1,
            stopped: false,
        })
    }

    /// Location of the host executable backing this renderer.
    #[must_use]
    pub fn location(&self) -> &HostLocation {
        &self.location
    }

    /// Hello metadata received from the host, or `None` if it has not arrived yet.
    #[must_use]
    pub fn hello(&self) -> Option<protocol::Hello> {
        self.session.shared.lock().hello.clone()
    }

    /// Returns a cloneable handle for navigating and interacting with the page.
    #[must_use]
    pub fn page(&self) -> Page {
        self.page.clone()
    }

    fn new_ring(&mut self, viewport: &Viewport) -> Result<protocol::Ring, LadybirdError> {
        let slot_len = (viewport.size.width as usize)
            .saturating_mul(viewport.size.height as usize)
            .saturating_mul(BYTES_PER_PIXEL)
            .max(BYTES_PER_PIXEL);
        let ring = Ring::create(self.next_generation, RING_SLOTS, slot_len).map_err(|source| {
            LadybirdError::Io {
                action: "create frame ring",
                source,
            }
        })?;
        self.next_generation += 1;
        let spec = ring.spec();
        self.session.shared.lock().rings.push(ring);
        Ok(spec)
    }

    fn send(&self, message: ToHost) -> Result<(), RendererError> {
        if self.stopped {
            return Err(RendererError::NotRunning);
        }
        self.session
            .shared
            .send(self.session.connection.outgoing(), message)
            .map_err(failed)
    }

    fn send_activity(&self) -> Result<(), RendererError> {
        self.send(ToHost::SetActivity(protocol::SetActivity {
            visible: self.activity != Activity::Hidden,
            focused: self.activity == Activity::Focused,
        }))
    }
}

fn failed(error: LadybirdError) -> RendererError {
    RendererError::Failed(Box::new(error))
}

impl Renderer for LadybirdRenderer {
    fn start(&mut self, viewport: Viewport, sink: EventSink) -> Result<(), RendererError> {
        if self.stopped || self.viewport.is_some() {
            return Err(RendererError::NotRunning);
        }
        let ring = self.new_ring(&viewport).map_err(failed)?;
        let init = ToHost::Init(protocol::Init {
            viewport: viewport.size.into(),
            device_pixel_ratio: f64::from(viewport.device_pixel_ratio),
            color_scheme: viewport.color_scheme.into(),
            max_fps: f64::from(viewport.max_fps),
            ring,
            bridge: BRIDGE.to_owned(),
        });
        let mut state = self.session.shared.lock();
        if let Some(error) = &state.ended {
            return Err(failed(clone_error(error)));
        }
        state.sink = Some(sink);
        // Flush any page calls queued before `start()` right after `Init`.
        let held = state.held.take().unwrap_or_default();
        for message in std::iter::once(init).chain(held) {
            connection::queue(self.session.connection.outgoing(), &message).map_err(failed)?;
        }
        drop(state);
        self.viewport = Some(viewport);
        Ok(())
    }

    fn set_viewport(&mut self, viewport: Viewport) -> Result<(), RendererError> {
        let Some(current) = self.viewport else {
            return Err(RendererError::NotRunning);
        };
        if viewport.size != current.size
            || (viewport.device_pixel_ratio - current.device_pixel_ratio).abs() > f32::EPSILON
        {
            let needed = viewport.size.area().saturating_mul(BYTES_PER_PIXEL as u64);
            let fits = self
                .session
                .shared
                .lock()
                .rings
                .last()
                .is_some_and(|ring| needed <= ring.slot_len() as u64);
            let ring = if fits {
                None
            } else {
                Some(self.new_ring(&viewport).map_err(failed)?)
            };
            self.send(ToHost::Resize(protocol::Resize {
                viewport: viewport.size.into(),
                device_pixel_ratio: f64::from(viewport.device_pixel_ratio),
                ring,
            }))?;
        }
        if viewport.color_scheme != current.color_scheme {
            self.send(ToHost::SetColorScheme(protocol::SetColorScheme {
                color_scheme: viewport.color_scheme.into(),
            }))?;
        }
        if (viewport.max_fps - current.max_fps).abs() > f32::EPSILON {
            self.send(ToHost::SetMaxFps(protocol::SetMaxFps {
                max_fps: f64::from(viewport.max_fps),
            }))?;
        }
        self.viewport = Some(viewport);
        Ok(())
    }

    fn input(&mut self, event: InputEvent) -> Result<(), RendererError> {
        match event {
            InputEvent::Focus(focused) => {
                self.activity = match (self.activity, focused) {
                    (Activity::Hidden, _) => Activity::Hidden,
                    (_, true) => Activity::Focused,
                    (_, false) => Activity::Visible,
                };
                self.send_activity()
            }
            InputEvent::Text(text) => self.send(ToHost::Paste(protocol::Paste { text })),
            // Ignore keys and buttons that Ladybird does not define codes for.
            InputEvent::Key(key) => input::key(&key).map_or(Ok(()), |key| self.send(key.into())),
            InputEvent::Pointer(pointer) => {
                input::pointer(&pointer).map_or(Ok(()), |mouse| self.send(mouse.into()))
            }
            InputEvent::Wheel(wheel) => self.send(input::wheel(&wheel).into()),
            _ => Err(RendererError::Unsupported {
                operation: "this kind of input",
            }),
        }
    }

    fn command(&mut self, command: Command) -> Result<(), RendererError> {
        let message = match command {
            Command::CloseDialog(answer) => ToHost::CloseDialog(protocol::CloseDialog {
                text: match answer {
                    DialogAnswer::Accept(text) => Some(text),
                    DialogAnswer::Cancel => None,
                },
            }),
            Command::CloseMenu(item) => ToHost::CloseMenu(protocol::CloseMenu { item }),
            Command::ReportSelection => ToHost::ReportSelection(protocol::ReportSelection {}),
            other => {
                return Err(RendererError::Unsupported {
                    operation: other.subject(),
                });
            }
        };
        self.send(message)
    }

    fn set_activity(&mut self, activity: Activity) -> Result<(), RendererError> {
        self.activity = activity;
        self.send_activity()
    }

    fn request_full_frame(&mut self) -> Result<(), RendererError> {
        self.send(ToHost::RequestFullFrame(protocol::RequestFullFrame {}))
    }

    fn stop(&mut self) -> Result<(), RendererError> {
        if !self.stopped {
            self.stopped = true;
            self.session.connection.shutdown(STOP_TIMEOUT);
        }
        Ok(())
    }
}

/// Thread-safe handle for loading content into and communicating with a [`LadybirdRenderer`] page.
///
/// Clones refer to the same underlying page.
#[derive(Debug, Clone)]
pub struct Page {
    shared: Arc<Shared>,
    outgoing: Option<Sender<Outgoing>>,
    requests: Arc<AtomicU64>,
}

impl Page {
    fn send(&self, message: ToHost) -> Result<(), LadybirdError> {
        self.shared.send(self.outgoing.as_ref(), message)
    }

    /// Navigates the page to an absolute `url`.
    ///
    /// # Errors
    ///
    /// Returns an error if the renderer has stopped or the URL exceeds the wire message limit.
    pub fn navigate(&self, url: &str) -> Result<(), LadybirdError> {
        self.send(ToHost::Navigate(protocol::Navigate {
            url: url.to_owned(),
        }))
    }

    /// Loads self-contained `html` directly without going through a file or HTTP server.
    ///
    /// # Errors
    ///
    /// Returns an error if the renderer has stopped or `html` exceeds the wire message limit.
    pub fn load_html(&self, html: &str) -> Result<(), LadybirdError> {
        self.send(ToHost::LoadHtml(protocol::LoadHtml {
            html: html.to_owned(),
        }))
    }

    /// Executes JavaScript `source` in the page.
    ///
    /// # Errors
    ///
    /// Returns an error if the renderer has stopped or `source` exceeds the wire message limit.
    pub fn run_script(&self, source: &str) -> Result<(), LadybirdError> {
        self.send(ToHost::RunScript(protocol::RunScript {
            source: source.to_owned(),
        }))
    }

    /// Reloads the current page.
    ///
    /// # Errors
    ///
    /// Returns an error if the renderer has stopped.
    pub fn reload(&self) -> Result<(), LadybirdError> {
        self.send(ToHost::Reload(protocol::Reload {}))
    }

    /// Stops an in-progress page load; does nothing if the page is idle.
    ///
    /// # Errors
    ///
    /// Returns an error if the renderer has stopped.
    pub fn stop_loading(&self) -> Result<(), LadybirdError> {
        self.send(ToHost::Stop(protocol::Stop {}))
    }

    /// Moves backward (`delta < 0`) or forward (`delta > 0`) in the page's navigation history.
    ///
    /// # Errors
    ///
    /// Returns an error if the renderer has stopped.
    pub fn traverse_history(&self, delta: i32) -> Result<(), LadybirdError> {
        self.send(ToHost::Traverse(protocol::Traverse { delta }))
    }

    /// Sets the page zoom factor (`1.0` for 100%, `2.0` for 200%).
    ///
    /// The zoom level persists across subsequent navigations in this view.
    ///
    /// # Errors
    ///
    /// Returns an error if the renderer has stopped.
    pub fn set_zoom(&self, level: f64) -> Result<(), LadybirdError> {
        self.send(ToHost::SetZoom(protocol::SetZoom { level }))
    }

    /// Requests a freshly painted screenshot of the current document.
    ///
    /// Returns the request ID matched by the resulting
    /// [`RendererEvent::Snapshot`](tgk_core::RendererEvent::Snapshot). Using a snapshot guarantees
    /// the image matches the latest DOM state, whereas regular frames may lag behind.
    ///
    /// # Errors
    ///
    /// Returns an error if the renderer has stopped.
    pub fn snapshot(&self) -> Result<u64, LadybirdError> {
        let request = self.requests.fetch_add(1, Ordering::Relaxed);
        self.send(ToHost::TakeScreenshot(protocol::TakeScreenshot { request }))?;
        Ok(request)
    }

    /// Sends a JSON `value` to the page's `tgk.onmessage` callback via the page bridge.
    ///
    /// # Errors
    ///
    /// Returns an error if the renderer has stopped or the serialized value exceeds the wire
    /// message limit.
    pub fn post_message(&self, value: &Json) -> Result<(), LadybirdError> {
        self.run_script(&format!("window.tgk && window.tgk._receive({value});"))
    }

    /// Evaluates a JavaScript `expression` (awaiting it if it returns a Promise) and returns the
    /// request ID for the matching [`RendererEvent::Reply`](tgk_core::RendererEvent::Reply).
    ///
    /// Requires the page bridge (`window.tgk`), which is injected automatically after load.
    ///
    /// # Errors
    ///
    /// Returns an error if the renderer has stopped or `expression` exceeds the wire message
    /// limit.
    pub fn evaluate(&self, expression: &str) -> Result<u64, LadybirdError> {
        let request = self.requests.fetch_add(1, Ordering::Relaxed);
        self.send(ToHost::Evaluate(protocol::Evaluate {
            source: format!(
                "window.tgk && window.tgk._evaluate({request}, async () => ({expression}\n));"
            ),
        }))?;
        Ok(request)
    }
}
