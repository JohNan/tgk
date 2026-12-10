//! Capturing a still screenshot of a web page.
//!
//! [`Capture`] drives a [`LadybirdRenderer`] through waiting for the page to settle, optionally
//! resizing the viewport to the full document height, and optionally rendering over black and
//! white to recover alpha transparency.
//!
//! Snapshots are requested explicitly via [`Page::snapshot`](crate::Page::snapshot) once the page
//! is ready so the image reflects the latest DOM state rather than a potentially lagging frame. If
//! Ladybird cannot paint a snapshot directly (for example, when the document is taller than
//! Ladybird's maximum screenshot size), [`Capture`] falls back to the latest rendered frame after
//! a short settle window.
//!
//! [`Capture`] is a non-blocking state machine fed by the caller's event loop. Callers without an
//! event loop can use [`Capture::run`] to drive it from an event channel.

use std::fmt;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use tgk_core::json::Json;
use tgk_core::kernel::recover_alpha;
use tgk_core::{
    AlphaMode, Command, ConsoleLevel, DialogAnswer, FrameBuffer, FrameHandle, PixelFormat,
    PixelSize, Renderer, RendererError, RendererEvent, Viewport,
};

use crate::error::LadybirdError;
use crate::renderer::LadybirdRenderer;

/// Quiet period before a page is considered idle.
const IDLE: Duration = Duration::from_millis(500);

/// Maximum number of recent console errors retained to include in timeout errors.
const KEPT_ERRORS: usize = 3;

/// Maximum `setTimeout` delay in JS (`2^31 - 1` ms), used to clamp [`Wait::Delay`].
const LONGEST_DELAY: Duration = Duration::from_millis(0x7fff_ffff);

/// Condition that determines when a page is ready to be captured.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Wait {
    /// Capture after the page finishes loading, fonts are ready, and a paint completes.
    Load,
    /// Capture after the page loads and produces no new frames for 500 ms.
    Idle,
    /// Capture after the page loads and the given duration elapses.
    Delay(Duration),
    /// Capture after the page loads and an element matches this CSS selector.
    Selector(String),
    /// Capture once the page calls `tgk.rendered()` via the page bridge.
    Rendered,
}

/// Configuration for capturing a still image of a page.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct CaptureOptions {
    /// Readiness condition to wait for before taking the screenshot.
    pub wait: Wait,
    /// Capture the full document height instead of just the initial viewport, up to `max_height`.
    pub full_page: bool,
    /// Recover a transparent background by rendering once over black and once over white.
    pub transparent: bool,
    /// Maximum time to wait for the capture, excluding any explicit [`Wait::Delay`].
    pub timeout: Duration,
    /// Maximum full-page capture height in device pixels.
    pub max_height: u32,
    /// Optional JavaScript to execute after the page loads and before waiting.
    pub script: Option<String>,
    /// Abort immediately on any console error instead of only attaching errors to timeouts.
    pub fail_on_errors: bool,
}

impl CaptureOptions {
    /// Creates capture options with the given `wait` condition.
    ///
    /// Defaults to viewport-only, opaque background, a 30-second timeout, and a 10,000-pixel
    /// maximum full-page height.
    #[must_use]
    pub fn new(wait: Wait) -> Self {
        Self {
            wait,
            full_page: false,
            transparent: false,
            timeout: Duration::from_secs(30),
            max_height: 10_000,
            script: None,
            fail_on_errors: false,
        }
    }

    /// Sets JavaScript to run once the page finishes loading.
    #[must_use]
    pub fn script(mut self, script: Option<String>) -> Self {
        self.script = script;
        self
    }

    /// Sets whether console errors abort the capture immediately.
    #[must_use]
    pub fn fail_on_errors(mut self, fail: bool) -> Self {
        self.fail_on_errors = fail;
        self
    }

    /// Sets whether to capture the full document height.
    #[must_use]
    pub fn full_page(mut self, full_page: bool) -> Self {
        self.full_page = full_page;
        self
    }

    /// Sets whether to recover a transparent background.
    #[must_use]
    pub fn transparent(mut self, transparent: bool) -> Self {
        self.transparent = transparent;
        self
    }

    /// Sets the capture timeout (excluding any [`Wait::Delay`]).
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

/// Errors that can occur while capturing a page.
#[derive(Debug)]
#[non_exhaustive]
pub enum CaptureError {
    /// The capture timed out before completing.
    Timeout {
        /// Description of the stage that timed out.
        waiting: &'static str,
        /// Recent console errors from the page, if any.
        errors: Vec<String>,
    },
    /// A helper script evaluated by `tgk` in the page failed.
    Script(String),
    /// Ladybird failed to load the page and displayed an error page instead.
    NotLoaded(String),
    /// The page logged a console error while `CaptureOptions::fail_on_errors` was enabled.
    Page(String),
    /// The renderer returned an error.
    Renderer(RendererError),
    /// Communicating with the Ladybird host failed.
    Ladybird(LadybirdError),
    /// No frame or snapshot was produced by the page.
    NoFrame,
    /// The renderer stopped before the capture completed.
    Stopped,
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout { waiting, errors } => {
                write!(f, "timed out waiting for page to {waiting}")?;
                if let Some(last) = errors.last() {
                    write!(f, " (last page error: {last})")?;
                }
                Ok(())
            }
            Self::Script(error) => write!(f, "page script failed: {error}"),
            Self::NotLoaded(why) => write!(f, "the page did not load: {why}"),
            Self::Page(error) => write!(f, "page error: {error}"),
            Self::Renderer(error) => error.fmt(f),
            Self::Ladybird(error) => error.fmt(f),
            Self::NoFrame => f.write_str("page produced no frame"),
            Self::Stopped => f.write_str("renderer stopped before capture finished"),
        }
    }
}

impl std::error::Error for CaptureError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Renderer(error) => Some(error),
            Self::Ladybird(error) => Some(error),
            Self::Timeout { .. }
            | Self::Script(_)
            | Self::NotLoaded(_)
            | Self::Page(_)
            | Self::NoFrame
            | Self::Stopped => None,
        }
    }
}

impl From<LadybirdError> for CaptureError {
    fn from(error: LadybirdError) -> Self {
        Self::Ladybird(error)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Loading,
    Idling,
    Asking {
        request: u64,
        step: Step,
    },
    Picturing {
        request: u64,
        step: Step,
    },
    /// Fallback when Ladybird cannot paint a full snapshot (e.g. page exceeds max screenshot
    /// height): collect live frames until `until` and use the latest one.
    Framing {
        step: Step,
        until: Instant,
    },
    Resizing {
        size: PixelSize,
    },
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Settle,
    Measure,
    OverBlack,
    OverWhite,
}

/// Non-blocking state machine for capturing a still image from a [`LadybirdRenderer`].
///
/// Feed renderer events into [`Capture::handle`] and call [`Capture::on_deadline`] whenever
/// [`Capture::deadline`] elapses without an event. Both methods return `Ok(Some(frame))` once the
/// final image is ready.
#[derive(Debug)]
pub struct Capture {
    options: CaptureOptions,
    viewport: Viewport,
    stage: Stage,
    deadline: Instant,
    /// Most recent live frame, used as a fallback if a snapshot cannot be painted.
    latest: Option<FrameHandle>,
    last_frame: Instant,
    loaded: bool,
    rendered_early: bool,
    measured: bool,
    over_black: Option<FrameHandle>,
    errors: Vec<String>,
}

impl Capture {
    /// Creates a new capture starting at `now` for a renderer initialized with `viewport`.
    #[must_use]
    pub fn new(options: CaptureOptions, viewport: Viewport, now: Instant) -> Self {
        let deadline = now + options.timeout;
        Self {
            options,
            viewport,
            stage: Stage::Loading,
            deadline,
            latest: None,
            last_frame: now,
            loaded: false,
            rendered_early: false,
            measured: false,
            over_black: None,
            errors: Vec::new(),
        }
    }

    /// Drives the capture to completion by reading events from `events`.
    ///
    /// Useful for callers that do not run their own event loop (such as CLI tools writing an image
    /// to disk).
    ///
    /// # Errors
    ///
    /// Returns any error from [`Capture::handle`], or [`CaptureError::Stopped`] if the event
    /// channel closes before the capture finishes.
    pub fn run(
        mut self,
        renderer: &mut LadybirdRenderer,
        events: &Receiver<RendererEvent>,
    ) -> Result<FrameHandle, CaptureError> {
        loop {
            let wait = self.deadline().saturating_duration_since(Instant::now());
            let picture = match events.recv_timeout(wait) {
                Ok(event) => self.handle(event, renderer, Instant::now())?,
                Err(RecvTimeoutError::Timeout) => self.on_deadline(renderer, Instant::now())?,
                Err(RecvTimeoutError::Disconnected) => return Err(CaptureError::Stopped),
            };
            if let Some(picture) = picture {
                return Ok(picture);
            }
        }
    }

    /// Returns the next time at which [`Capture::on_deadline`] should be called if no events
    /// arrive first.
    #[must_use]
    pub fn deadline(&self) -> Instant {
        match self.stage {
            Stage::Idling => (self.last_frame + IDLE).min(self.deadline),
            Stage::Framing { until, .. } => until.min(self.deadline),
            _ => self.deadline,
        }
    }

    /// Advances the capture with the next renderer `event`, returning the final frame when ready.
    ///
    /// # Errors
    ///
    /// Returns an error if the page fails to load, a page script fails, the renderer stops or
    /// errors, or the capture times out.
    pub fn handle(
        &mut self,
        event: RendererEvent,
        renderer: &mut LadybirdRenderer,
        now: Instant,
    ) -> Result<Option<FrameHandle>, CaptureError> {
        match event {
            RendererEvent::Frame(frame) => {
                self.last_frame = now;
                let size = frame.size();
                self.latest = Some(frame);
                if let Stage::Resizing { size: wanted } = self.stage
                    && size == wanted
                {
                    self.ask(Step::Settle, renderer)?;
                }
            }
            RendererEvent::Ready if self.stage == Stage::Loading && !self.loaded => {
                self.loaded = true;
                if let Some(script) = &self.options.script {
                    renderer.page().run_script(script)?;
                }
                match self.options.wait {
                    // Honor an early `tgk.rendered()` unless we just ran a custom script that may
                    // update the page and signal again.
                    Wait::Rendered if self.rendered_early && self.options.script.is_none() => {
                        return self.settled(renderer, now);
                    }
                    Wait::Rendered => {}
                    Wait::Idle => self.stage = Stage::Idling,
                    _ => self.wait_for_page(renderer)?,
                }
            }
            RendererEvent::Rendered
                if self.stage == Stage::Loading && self.options.wait == Wait::Rendered =>
            {
                if self.loaded {
                    return self.settled(renderer, now);
                }
                self.rendered_early = true;
            }
            RendererEvent::Reply { request, result } => {
                if let Stage::Asking {
                    request: awaited,
                    step,
                } = self.stage
                    && request == awaited
                {
                    let value = result.map_err(CaptureError::Script)?;
                    return self.answered(step, &value, renderer, now);
                }
            }
            RendererEvent::Snapshot { request, picture } => {
                if let Stage::Picturing {
                    request: awaited,
                    step,
                } = self.stage
                    && request == awaited
                {
                    match picture {
                        Some(picture) => return self.pictured(step, Some(picture), renderer, now),
                        // Ladybird returns `None` when a document exceeds its max screenshot size;
                        // wait briefly for the live view frames to catch up and use the latest one.
                        None => {
                            self.stage = Stage::Framing {
                                step,
                                until: now + IDLE,
                            };
                        }
                    }
                }
            }
            RendererEvent::Console(entry) if entry.level == ConsoleLevel::Error => {
                if self.options.fail_on_errors {
                    return Err(CaptureError::Page(entry.text));
                }
                if self.errors.len() == KEPT_ERRORS {
                    self.errors.remove(0);
                }
                self.errors.push(entry.text);
            }
            // Auto-dismiss modal dialogs and select menus so headless captures don't hang.
            RendererEvent::Dialog(_) => {
                renderer
                    .command(Command::CloseDialog(DialogAnswer::Cancel))
                    .map_err(CaptureError::Renderer)?;
            }
            RendererEvent::Menu(_) => {
                renderer
                    .command(Command::CloseMenu(None))
                    .map_err(CaptureError::Renderer)?;
            }
            RendererEvent::Error(error) => return Err(CaptureError::Renderer(error)),
            RendererEvent::Closed => return Err(CaptureError::Stopped),
            _ => {}
        }
        self.after_frames(renderer, now)
    }

    /// Advances timers and timeouts after [`Capture::deadline`] has passed, returning the final
    /// frame if the capture finishes.
    ///
    /// # Errors
    ///
    /// Returns any error from [`Capture::handle`], including [`CaptureError::Timeout`].
    pub fn on_deadline(
        &mut self,
        renderer: &mut LadybirdRenderer,
        now: Instant,
    ) -> Result<Option<FrameHandle>, CaptureError> {
        if self.stage == Stage::Idling && now >= self.last_frame + IDLE {
            self.ask(Step::Settle, renderer)?;
        }
        self.after_frames(renderer, now)
    }

    fn after_frames(
        &mut self,
        renderer: &LadybirdRenderer,
        now: Instant,
    ) -> Result<Option<FrameHandle>, CaptureError> {
        match self.stage {
            Stage::Framing { step, until } if now >= until => {
                let frame = self.latest.take();
                self.pictured(step, frame, renderer, now)
            }
            _ => self.check_time(now),
        }
    }

    fn check_time(&self, now: Instant) -> Result<Option<FrameHandle>, CaptureError> {
        if now < self.deadline || self.stage == Stage::Done {
            return Ok(None);
        }
        let waiting = match self.stage {
            Stage::Loading if self.options.wait == Wait::Rendered => "signal tgk.rendered()",
            Stage::Loading => "finish loading",
            Stage::Idling => "become idle",
            Stage::Resizing { .. } => "render at full height",
            Stage::Picturing { .. } | Stage::Framing { .. } => "paint snapshot",
            Stage::Asking { .. } | Stage::Done => "settle",
        };
        Err(CaptureError::Timeout {
            waiting,
            errors: self.errors.clone(),
        })
    }

    fn wait_for_page(&mut self, renderer: &LadybirdRenderer) -> Result<(), CaptureError> {
        let options = Json::object(self.wait_options());
        let request = renderer
            .page()
            .evaluate(&format!("tgk._settle({options})"))?;
        self.stage = Stage::Asking {
            request,
            step: Step::Settle,
        };
        Ok(())
    }

    fn wait_options(&mut self) -> Vec<(&'static str, Json)> {
        match &self.options.wait {
            Wait::Selector(selector) => vec![("selector", Json::from(selector.as_str()))],
            Wait::Delay(delay) => {
                let delay = (*delay).min(LONGEST_DELAY);
                // Add the requested delay on top of the base capture timeout.
                self.deadline += delay;
                let milliseconds = i32::try_from(delay.as_millis()).unwrap_or(i32::MAX);
                vec![("delay", Json::from(milliseconds))]
            }
            _ => Vec::new(),
        }
    }

    fn ask(&mut self, step: Step, renderer: &LadybirdRenderer) -> Result<(), CaptureError> {
        let page = renderer.page();
        let request = match step {
            Step::Settle => page.evaluate("tgk._settle()")?,
            Step::Measure => page.evaluate(
                "[document.documentElement.scrollWidth, Math.max(document.documentElement.\
                 scrollHeight, document.body ? document.body.scrollHeight : 0)]",
            )?,
            Step::OverBlack | Step::OverWhite => {
                let color = if step == Step::OverBlack {
                    "#000"
                } else {
                    "#fff"
                };
                page.evaluate(&format!(
                    "(document.documentElement.style.setProperty('background', '{color}', \
                     'important'), tgk._settle())"
                ))?
            }
        };
        self.stage = Stage::Asking { request, step };
        Ok(())
    }

    fn answered(
        &mut self,
        step: Step,
        value: &Json,
        renderer: &mut LadybirdRenderer,
        now: Instant,
    ) -> Result<Option<FrameHandle>, CaptureError> {
        match step {
            Step::Measure => {
                self.measured = true;
                let height = value.at(1).and_then(Json::as_f64).ok_or_else(|| {
                    CaptureError::Script("page dimensions returned a non-number".to_owned())
                })?;
                let ratio = f64::from(self.viewport.device_pixel_ratio);
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "clamped to the range of u32 first"
                )]
                let pixels = (height * ratio).ceil().clamp(1.0, f64::from(u32::MAX)) as u32;
                let height = pixels.min(self.options.max_height);
                if height == self.viewport.size.height {
                    return self.settled(renderer, now);
                }
                self.viewport.size = PixelSize::new(self.viewport.size.width, height);
                renderer
                    .set_viewport(self.viewport)
                    .map_err(CaptureError::Renderer)?;
                self.stage = Stage::Resizing {
                    size: self.viewport.size,
                };
                Ok(None)
            }
            Step::Settle => {
                if let Some(Json::String(why)) = value.get("notLoaded") {
                    return Err(CaptureError::NotLoaded(why.clone()));
                }
                self.settled(renderer, now)
            }
            Step::OverBlack | Step::OverWhite => {
                self.picture(step, renderer)?;
                self.check_time(now)
            }
        }
    }

    fn settled(
        &mut self,
        renderer: &LadybirdRenderer,
        now: Instant,
    ) -> Result<Option<FrameHandle>, CaptureError> {
        if self.options.full_page && !self.measured {
            self.ask(Step::Measure, renderer)?;
        } else if self.options.transparent {
            self.ask(Step::OverBlack, renderer)?;
        } else {
            self.picture(Step::Settle, renderer)?;
        }
        self.check_time(now)
    }

    fn picture(&mut self, step: Step, renderer: &LadybirdRenderer) -> Result<(), CaptureError> {
        let request = renderer.page().snapshot()?;
        self.stage = Stage::Picturing { request, step };
        Ok(())
    }

    fn pictured(
        &mut self,
        step: Step,
        picture: Option<FrameHandle>,
        renderer: &LadybirdRenderer,
        now: Instant,
    ) -> Result<Option<FrameHandle>, CaptureError> {
        match step {
            Step::OverBlack => {
                self.over_black = Some(picture.ok_or(CaptureError::NoFrame)?);
                self.ask(Step::OverWhite, renderer)?;
                self.check_time(now)
            }
            Step::OverWhite => {
                let black = self.over_black.take().ok_or(CaptureError::NoFrame)?;
                self.stage = Stage::Done;
                // In frame-fallback mode, if switching the background to white produced no new
                // frame, the page painted nothing transparent and is completely opaque.
                transparent(&black, picture.as_ref().unwrap_or(&black)).map(Some)
            }
            Step::Settle | Step::Measure => {
                self.stage = Stage::Done;
                picture.ok_or(CaptureError::NoFrame).map(Some)
            }
        }
    }
}

fn transparent(black: &FrameHandle, white: &FrameHandle) -> Result<FrameHandle, CaptureError> {
    let size = black.size();
    if white.size() != size {
        return Err(CaptureError::Script(
            "page changed size between black and white renders".to_owned(),
        ));
    }
    let mut out = FrameBuffer::new(size, PixelFormat::Rgba8, AlphaMode::Straight);
    let (black, white) = (black.view(), white.view());
    for y in 0..size.height {
        let row = out.row_mut(y);
        recover_alpha(black.row(y), white.row(y), row);
    }
    Ok(FrameHandle::owned(out))
}

#[cfg(test)]
mod tests {
    use tgk_core::PixelSize;

    use super::*;

    #[test]
    fn a_delay_comes_once_the_page_has_loaded_on_top_of_the_time_a_capture_may_take() {
        let now = Instant::now();
        let viewport = Viewport::new(PixelSize::new(4, 4));
        let usual = now + Duration::from_secs(30);
        let capture = |wait| Capture::new(CaptureOptions::new(wait), viewport, now);
        let mut load = capture(Wait::Load);
        assert_eq!(load.wait_options(), Vec::new());
        assert_eq!(load.deadline(), usual);
        // Before loading finishes, a Wait::Delay capture still uses the base timeout.
        let mut delay = capture(Wait::Delay(Duration::from_secs(45)));
        assert_eq!(delay.deadline(), usual);
        assert_eq!(delay.wait_options(), [("delay", Json::from(45_000))]);
        assert_eq!(delay.deadline(), usual + Duration::from_secs(45));
        // Clamp delays to JavaScript's maximum timer duration.
        let mut longest = capture(Wait::Delay(Duration::MAX));
        assert_eq!(longest.wait_options(), [("delay", Json::from(i32::MAX))]);
        assert_eq!(longest.deadline(), usual + LONGEST_DELAY);
        let mut selector = capture(Wait::Selector("#chart".to_owned()));
        assert_eq!(
            selector.wait_options(),
            [("selector", Json::from("#chart"))]
        );
        assert_eq!(selector.deadline(), usual);
    }
}
