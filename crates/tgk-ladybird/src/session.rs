//! Active session with a `tgk-ladybird-host` process.
//!
//! Dispatches incoming protocol messages on the reader thread: copies frames out of the
//! shared-memory ring, forwards page events to the renderer sink, and reassembles decoded images
//! for waiting callers.

use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tgk_core::json::Json;
use tgk_core::{
    AlphaMode, Choice, ConsoleEntry, ConsoleLevel, Dialog, DialogKind, EventSink, FrameBuffer,
    FrameHandle, Menu, MenuItem, PixelFormat, PixelPoint, PixelRect, PixelSize, RendererError,
    RendererEvent,
};

use crate::connection::{self, Connection, Incoming, Outgoing, Spawn};
use crate::error::LadybirdError;
use crate::image::{DecodedImage, ImageFrame};
use crate::input;
use crate::mirror::Mirror;
use crate::protocol::{self, FromHost, ToHost, VERSION};
use crate::ring::{Ring, SlotError};

/// Maximum total pixel bytes accepted across all frames of a single decoded image.
pub(crate) const MAX_DECODED_BYTES: usize = 512 << 20;

/// Maximum number of frames accepted for a single decoded animation.
pub(crate) const MAX_DECODED_FRAMES: usize = 10_000;

#[derive(Debug, Default)]
struct Decode {
    size: PixelSize,
    alpha: Option<AlphaMode>,
    loops: u32,
    frames: Vec<ImageFrame>,
    /// `(frame_index, byte_offset)` where the next `ImageData` chunk must land.
    next: (usize, usize),
    result: Option<Result<DecodedImage, LadybirdError>>,
}

/// State shared between the reader thread and callers holding the session or [`Page`](crate::Page).
#[derive(Debug)]
pub(crate) struct State {
    pub(crate) sink: Option<EventSink>,
    /// Page messages queued before `Renderer::start` creates the view.
    pub(crate) held: Option<Vec<ToHost>>,
    pub(crate) ended: Option<Arc<LadybirdError>>,
    pub(crate) hello: Option<protocol::Hello>,
    decodes: HashMap<u32, Decode>,
    next_request: u32,
}

#[derive(Debug)]
pub(crate) struct Shared {
    state: Mutex<State>,
    /// Active frame rings; older rings stay around until `RingMapped` confirms the host switched.
    /// Locked separately from `state` so copying a frame never delays messages to the host.
    rings: Mutex<Vec<Ring>>,
    /// Notified when hello arrives, an image decode finishes, or the session ends.
    changed: Condvar,
}

impl Shared {
    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn rings(&self) -> MutexGuard<'_, Vec<Ring>> {
        self.rings.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sends `message` to the host, or buffers it in `held` if the view has not been started yet.
    pub(crate) fn send(
        &self,
        outgoing: Option<&Sender<Outgoing>>,
        message: ToHost,
    ) -> Result<(), LadybirdError> {
        let mut state = self.lock();
        if let Some(error) = &state.ended {
            return Err(clone_error(error));
        }
        if let Some(held) = state.held.as_mut() {
            held.push(message);
            return Ok(());
        }
        drop(state);
        connection::queue(outgoing, &message)
    }
}

#[derive(Debug)]
pub(crate) struct Session {
    pub(crate) connection: Connection,
    pub(crate) shared: Arc<Shared>,
}

impl Session {
    pub(crate) fn spawn(path: &std::path::Path, options: &Spawn) -> Result<Self, LadybirdError> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                sink: None,
                held: Some(Vec::new()),
                ended: None,
                hello: None,
                decodes: HashMap::new(),
                next_request: 1,
            }),
            rings: Mutex::new(Vec::new()),
            changed: Condvar::new(),
        });
        let reader_shared = Arc::clone(&shared);
        let reader_path = path.to_owned();
        let connection = Connection::spawn(path, options, move |outgoing| {
            let mut reader = Reader {
                shared: reader_shared,
                outgoing,
                mirror: Mirror::new(),
                damage: Vec::new(),
                path: reader_path,
            };
            move |incoming| reader.handle(incoming)
        })?;
        Ok(Self { connection, shared })
    }

    /// Blocks until the host sends its `Hello` message or the session fails (including timeout).
    pub(crate) fn hello(&self) -> Result<protocol::Hello, LadybirdError> {
        let mut state = self.shared.lock();
        loop {
            if let Some(hello) = &state.hello {
                return Ok(hello.clone());
            }
            if let Some(error) = &state.ended {
                return Err(clone_error(error));
            }
            state = self
                .shared
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    pub(crate) fn decode(
        &self,
        bytes: Vec<u8>,
        timeout: Duration,
    ) -> Result<DecodedImage, LadybirdError> {
        let request = {
            let mut state = self.shared.lock();
            let request = state.next_request;
            state.next_request = state.next_request.wrapping_add(1);
            state.decodes.insert(request, Decode::default());
            request
        };
        let sent = connection::queue(
            self.connection.outgoing(),
            &ToHost::DecodeImage(protocol::DecodeImage {
                request,
                bytes: protocol::wire::Bytes(bytes),
            }),
        );
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.lock();
        if let Err(error) = sent {
            state.decodes.remove(&request);
            return Err(error);
        }
        loop {
            if let Some(result) = state
                .decodes
                .get_mut(&request)
                .and_then(|decode| decode.result.take())
            {
                state.decodes.remove(&request);
                return result;
            }
            if let Some(error) = state.ended.clone() {
                state.decodes.remove(&request);
                return Err(clone_error(&error));
            }
            let now = Instant::now();
            if now >= deadline {
                state.decodes.remove(&request);
                return Err(LadybirdError::Timeout {
                    what: "decode image",
                });
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// Produces an owned copy of a shared session error for returning to individual callers.
pub(crate) fn clone_error(error: &LadybirdError) -> LadybirdError {
    match error {
        LadybirdError::Exited { status } => LadybirdError::Exited { status: *status },
        LadybirdError::Stopped => LadybirdError::Stopped,
        LadybirdError::Version { path, found } => LadybirdError::Version {
            path: path.clone(),
            found: found.clone(),
        },
        LadybirdError::NoHello { path } => LadybirdError::NoHello { path: path.clone() },
        LadybirdError::NotStarted { path } => LadybirdError::NotStarted { path: path.clone() },
        LadybirdError::Protocol(error) => LadybirdError::Protocol(*error),
        LadybirdError::Crashed { reason } => LadybirdError::Crashed {
            reason: reason.clone(),
        },
        LadybirdError::Unexpected(what) => LadybirdError::Unexpected(what.clone()),
        other => LadybirdError::Unexpected(other.to_string()),
    }
}

fn in_ring<T>(shared: &Shared, generation: u32, copy: impl FnOnce(&Ring) -> T) -> Option<T> {
    shared
        .rings()
        .iter()
        .find(|ring| ring.generation() == generation)
        .map(copy)
}

struct Reader {
    shared: Arc<Shared>,
    outgoing: Sender<Outgoing>,
    mirror: Mirror,
    damage: Vec<PixelRect>,
    path: std::path::PathBuf,
}

impl Reader {
    fn handle(&mut self, incoming: Incoming) -> bool {
        match incoming {
            Incoming::Message(message) => match self.message(message) {
                Ok(()) => true,
                Err(error) => {
                    self.end(Some(error));
                    false
                }
            },
            Incoming::Ended(error) => {
                self.end(error);
                false
            }
        }
    }

    fn end(&mut self, error: Option<LadybirdError>) {
        let error = Arc::new(error.unwrap_or(LadybirdError::Stopped));
        let sink = {
            let mut state = self.shared.lock();
            if state.ended.is_some() {
                return;
            }
            state.ended = Some(Arc::clone(&error));
            for decode in state.decodes.values_mut() {
                decode
                    .result
                    .get_or_insert_with(|| Err(clone_error(&error)));
            }
            state.sink.clone()
        };
        self.shared.changed.notify_all();
        if let Some(sink) = sink {
            if !matches!(*error, LadybirdError::Stopped) {
                let _ = sink.send(RendererEvent::Error(RendererError::Failed(Box::new(
                    clone_error(&error),
                ))));
            }
            let _ = sink.send(RendererEvent::Closed);
        }
    }

    fn sink(&self) -> Option<EventSink> {
        self.shared.lock().sink.clone()
    }

    fn deliver(&self, event: RendererEvent) {
        if let Some(sink) = self.sink() {
            let _ = sink.send(event);
        }
    }

    fn message(&mut self, message: FromHost) -> Result<(), LadybirdError> {
        match message {
            FromHost::Hello(hello) => {
                if !VERSION.accepts(&hello.version) {
                    return Err(LadybirdError::Version {
                        path: self.path.clone(),
                        found: hello.version,
                    });
                }
                self.shared.lock().hello = Some(hello);
                self.shared.changed.notify_all();
            }
            FromHost::RingMapped(mapped) => {
                let mut rings = self.shared.rings();
                let Some(index) = rings
                    .iter()
                    .position(|ring| ring.generation() == mapped.generation)
                else {
                    return Err(LadybirdError::Unexpected(format!(
                        "host mapped unknown ring generation {}",
                        mapped.generation
                    )));
                };
                // Drop superseded rings; the host will not write to them again.
                rings.drain(..index);
                rings[0].unlink();
            }
            FromHost::Frame(frame) => self.frame(&frame)?,
            // Loading state is driven by `LoadingChanged`, which also covers stopped/canceled loads.
            FromHost::LoadStarted(_) => {}
            FromHost::LoadFinished(_) => self.deliver(RendererEvent::Ready),
            FromHost::LoadingChanged(changed) => {
                self.deliver(RendererEvent::Loading(changed.loading));
            }
            FromHost::HistoryChanged(changed) => self.deliver(RendererEvent::History {
                back: changed.back,
                forward: changed.forward,
            }),
            FromHost::TitleChanged(title) => self.deliver(RendererEvent::Title(title.title)),
            FromHost::UrlChanged(url) => self.deliver(RendererEvent::Url(url.url)),
            FromHost::Console(console) => self.deliver(RendererEvent::Console(ConsoleEntry {
                level: console.level.into(),
                text: console.text,
            })),
            FromHost::PageMessage(message) => self.page_message(&message.kind, &message.data),
            FromHost::Crashed(crashed) => self.deliver(RendererEvent::Error(
                RendererError::Failed(Box::new(LadybirdError::Crashed {
                    reason: crashed.reason,
                })),
            )),
            FromHost::ImageDecoded(decoded) => self.image_decoded(&decoded),
            FromHost::ImageData(data) => self.image_data(&data)?,
            FromHost::DecodeFailed(failed) => {
                self.finish_decode(
                    failed.request,
                    Err(LadybirdError::Decode {
                        reason: failed.reason,
                    }),
                );
            }
            FromHost::CursorChanged(changed) => {
                self.deliver(RendererEvent::PointerShape(input::shape(changed.cursor)));
            }
            FromHost::TooltipChanged(changed) => self.deliver(RendererEvent::Tooltip(changed.text)),
            FromHost::LinkHovered(hovered) => self.deliver(RendererEvent::Link(hovered.url)),
            FromHost::DialogRequested(request) => self.deliver(RendererEvent::Dialog(Dialog {
                kind: match request.kind {
                    protocol::DialogKind::Alert => DialogKind::Alert,
                    protocol::DialogKind::Confirm => DialogKind::Confirm,
                    protocol::DialogKind::Prompt => DialogKind::Prompt {
                        default: request.initial,
                    },
                },
                message: request.message,
            })),
            FromHost::MenuRequested(request) => self.deliver(RendererEvent::Menu(menu(request))),
            FromHost::SelectionReported(reported) => {
                self.deliver(RendererEvent::Selection(reported.text));
            }
            FromHost::ClipboardWritten(written) => {
                self.deliver(RendererEvent::Clipboard(written.text));
            }
            FromHost::Notice(notice) => self.deliver(RendererEvent::Notice(notice.text)),
            FromHost::ScreenshotTaken(taken) => {
                let picture = match &taken.picture {
                    Some(picture) => self.picture(picture)?,
                    None => None,
                };
                self.deliver(RendererEvent::Snapshot {
                    request: taken.request,
                    picture,
                });
            }
        }
        Ok(())
    }

    fn frame(&mut self, frame: &protocol::Frame) -> Result<(), LadybirdError> {
        let size = PixelSize::from(&frame.size);
        self.damage.clear();
        self.damage.extend(frame.damage.iter().map(PixelRect::from));
        let copied = in_ring(&self.shared, frame.generation, |ring| {
            self.mirror.frame(
                size,
                frame.alpha.into(),
                &self.damage,
                |rect, out, stride| {
                    ring.copy_rect(frame.slot, size, frame.stride as usize, rect, out, stride)
                },
            )
        });
        // Ignore frames from an older ring we already retired.
        let Some(copied) = copied else {
            return Ok(());
        };
        self.release(frame.generation, frame.slot);
        let copied = copied.map_err(|error| LadybirdError::Unexpected(error.to_string()))?;
        self.deliver(RendererEvent::Frame(copied));
        Ok(())
    }

    fn release(&self, generation: u32, slot: u32) {
        let _ = self.outgoing.send(Outgoing::Release { generation, slot });
    }

    fn picture(&self, picture: &protocol::Picture) -> Result<Option<FrameHandle>, LadybirdError> {
        let size = PixelSize::from(&picture.size);
        let stride = picture.stride as usize;
        let copied = in_ring(&self.shared, picture.generation, |ring| {
            // Validate dimensions against the slot before allocating a potentially huge buffer.
            if !ring.holds(size, stride) {
                return Err(SlotError::BadLayout);
            }
            let mut buffer = FrameBuffer::new(size, PixelFormat::Bgra8, picture.alpha.into());
            let out_stride = buffer.stride();
            ring.copy_rect(
                picture.slot,
                size,
                stride,
                PixelRect::from_size(size),
                buffer.pixels_mut(),
                out_stride,
            )?;
            buffer.damage_mut().set_rect(PixelRect::from_size(size));
            Ok(FrameHandle::owned(buffer))
        });
        self.release(picture.generation, picture.slot);
        copied
            .transpose()
            .map_err(|error| LadybirdError::Unexpected(error.to_string()))
    }

    fn page_message(&self, kind: &str, data: &str) {
        let event = match kind {
            "message" => match Json::parse(data) {
                Ok(json) => RendererEvent::Message(json),
                Err(error) => console(
                    ConsoleLevel::Warning,
                    format!("page message is not valid JSON: {error}"),
                ),
            },
            "rendered" => RendererEvent::Rendered,
            "error" => console(ConsoleLevel::Error, data.to_owned()),
            "reply" => match reply(data) {
                Some((request, result)) => RendererEvent::Reply { request, result },
                None => console(
                    ConsoleLevel::Warning,
                    "malformed reply from page bridge".to_owned(),
                ),
            },
            // Ignore unknown message kinds from newer bridge scripts.
            _ => return,
        };
        self.deliver(event);
    }

    fn image_decoded(&self, decoded: &protocol::ImageDecoded) {
        let size = PixelSize::from(&decoded.size);
        let frames = decoded.durations.len();
        let frame_len = (size.width as usize)
            .checked_mul(size.height as usize)
            .and_then(|pixels| pixels.checked_mul(4));
        let result = match frame_len {
            _ if frames == 0 || size.area() == 0 => Some(Err(LadybirdError::Decode {
                reason: "image is empty".to_owned(),
            })),
            Some(len)
                if frames <= MAX_DECODED_FRAMES
                    && len.saturating_mul(frames) <= MAX_DECODED_BYTES =>
            {
                None
            }
            _ => Some(Err(LadybirdError::Decode {
                reason: format!("{frames} frames of {size} exceed the size limit"),
            })),
        };
        let mut state = self.shared.lock();
        let Some(decode) = state.decodes.get_mut(&decoded.request) else {
            return;
        };
        decode.size = size;
        decode.alpha = Some(decoded.alpha.into());
        decode.loops = decoded.loops;
        decode.frames = decoded
            .durations
            .iter()
            .map(|&ms| ImageFrame {
                buffer: FrameBuffer::default(),
                duration: Duration::from_millis(u64::from(ms)),
            })
            .collect();
        decode.result = result;
        drop(state);
        self.shared.changed.notify_all();
    }

    fn image_data(&self, data: &protocol::ImageData) -> Result<(), LadybirdError> {
        let mut state = self.shared.lock();
        let Some(decode) = state.decodes.get_mut(&data.request) else {
            return Ok(());
        };
        let Some(alpha) = decode.alpha else {
            return Err(LadybirdError::Unexpected(
                "received image pixels before ImageDecoded header".to_owned(),
            ));
        };
        if decode.result.is_some() {
            return Ok(());
        }
        let (frame, offset) = decode.next;
        let in_order = usize::try_from(data.frame).ok() == Some(frame)
            && usize::try_from(data.offset).ok() == Some(offset);
        let size = decode.size;
        let Some(ImageFrame { buffer, .. }) = decode.frames.get_mut(frame).filter(|_| in_order)
        else {
            return Err(LadybirdError::Unexpected(
                "received image pixels out of order".to_owned(),
            ));
        };
        if buffer.size() != size {
            *buffer = FrameBuffer::new(size, PixelFormat::Bgra8, alpha);
        }
        let end = offset + data.pixels.0.len();
        let Some(target) = buffer.pixels_mut().get_mut(offset..end) else {
            return Err(LadybirdError::Unexpected(
                "received more image pixels than fit in frame".to_owned(),
            ));
        };
        target.copy_from_slice(&data.pixels.0);
        let done_frame = end == buffer.pixels().len();
        decode.next = if done_frame {
            (frame + 1, 0)
        } else {
            (frame, end)
        };
        if done_frame && frame + 1 == decode.frames.len() {
            let decoded = DecodedImage::new(std::mem::take(&mut decode.frames), decode.loops);
            decode.result = Some(Ok(decoded));
            drop(state);
            self.shared.changed.notify_all();
        }
        Ok(())
    }

    fn finish_decode(&self, request: u32, result: Result<DecodedImage, LadybirdError>) {
        let mut state = self.shared.lock();
        if let Some(decode) = state.decodes.get_mut(&request) {
            decode.result = Some(result);
        }
        drop(state);
        self.shared.changed.notify_all();
    }
}

/// Groups flat protocol menu entries into nested `MenuItem::Group` sections.
fn menu(request: protocol::MenuRequested) -> Menu {
    let mut items = Vec::new();
    for item in request.items {
        let choice = Choice {
            id: item.id,
            label: item.label,
            selected: item.selected,
            enabled: !item.disabled,
        };
        match item.kind {
            protocol::MenuItemKind::Choice if item.grouped => {
                if let Some(MenuItem::Group { choices, .. }) = items.last_mut() {
                    choices.push(choice);
                } else {
                    items.push(MenuItem::Choice(choice));
                }
            }
            protocol::MenuItemKind::Choice => items.push(MenuItem::Choice(choice)),
            protocol::MenuItemKind::Group => items.push(MenuItem::Group {
                label: choice.label,
                choices: Vec::new(),
            }),
            protocol::MenuItemKind::Separator => items.push(MenuItem::Separator),
        }
    }
    let at = |value: i32| u32::try_from(value).unwrap_or(0);
    Menu {
        position: PixelPoint::new(at(request.x), at(request.y)),
        min_width: request.min_width,
        items,
    }
}

fn console(level: ConsoleLevel, text: String) -> RendererEvent {
    RendererEvent::Console(ConsoleEntry { level, text })
}

/// Parses a bridge reply payload (`{"request": n, "value": v}` or `{"request": n, "error": s}`).
fn reply(data: &str) -> Option<(u64, Result<Json, String>)> {
    let json = Json::parse(data).ok()?;
    let request = json.get("request")?.as_u64()?;
    let result = match json.get("error") {
        Some(error) => Err(error
            .as_str()
            .unwrap_or("script evaluation failed")
            .to_owned()),
        None => Ok(json.get("value").cloned().unwrap_or(Json::Null)),
    };
    Some((request, result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menus_gather_groups_and_start_on_the_view() {
        let item = |kind, id, label: &str, grouped| protocol::MenuItem {
            kind,
            id,
            label: label.to_owned(),
            selected: id == 2,
            disabled: id == 3,
            grouped,
        };
        let menu = menu(protocol::MenuRequested {
            x: -5,
            y: 40,
            min_width: 120,
            items: vec![
                item(protocol::MenuItemKind::Choice, 1, "Apple", false),
                item(protocol::MenuItemKind::Group, 0, "Citrus", false),
                item(protocol::MenuItemKind::Choice, 2, "Lemon", true),
                item(protocol::MenuItemKind::Choice, 3, "Lime", true),
                item(protocol::MenuItemKind::Separator, 0, "", false),
                item(protocol::MenuItemKind::Choice, 4, "Pear", false),
            ],
        });
        assert_eq!(menu.position, PixelPoint::new(0, 40));
        assert_eq!(menu.min_width, 120);
        let choice = |id, label: &str| Choice {
            id,
            label: label.to_owned(),
            selected: id == 2,
            enabled: id != 3,
        };
        assert_eq!(
            menu.items,
            [
                MenuItem::Choice(choice(1, "Apple")),
                MenuItem::Group {
                    label: "Citrus".to_owned(),
                    choices: vec![choice(2, "Lemon"), choice(3, "Lime")],
                },
                MenuItem::Separator,
                MenuItem::Choice(choice(4, "Pear")),
            ]
        );
    }

    #[test]
    fn replies_carry_values_or_errors() {
        assert_eq!(
            reply(r#"{"request": 3, "value": [800, 600]}"#),
            Some((3, Ok(Json::Array(vec![Json::Int(800), Json::Int(600)]))))
        );
        assert_eq!(reply(r#"{"request": 4}"#), Some((4, Ok(Json::Null))));
        assert_eq!(
            reply(r#"{"request": 5, "error": "ReferenceError: x"}"#),
            Some((5, Err("ReferenceError: x".to_owned())))
        );
        assert_eq!(reply(r#"{"value": 1}"#), None);
        assert_eq!(reply("not json"), None);
    }
}
