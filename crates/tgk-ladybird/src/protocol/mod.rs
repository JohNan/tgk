//! Binary wire protocol between `tgk` and `tgk-ladybird-host`.
//!
//! Messages travel over the host's stdin Unix socket as little-endian frames:
//! `u32 length | u16 type | fields`, where `length` includes the 2-byte type code and is at most
//! [`MAX_MESSAGE_LEN`]. Strings and byte buffers are prefixed with a `u32` byte length, lists with
//! a `u32` item count, and optionals with a `0`/`1` tag byte. Live rendered frames use a
//! shared-memory [`Ring`] instead of the socket; only one-shot decoded images travel inline.
//!
//! This module is the single source of truth for the protocol. `cargo xtask gen-host-protocol`
//! generates `hosts/ladybird/src/Protocol.h` from [`ToHost::SCHEMA`] and [`FromHost::SCHEMA`]
//! along with golden round-trip vectors from [`samples`].
//!
//! On startup, the host sends [`Hello`] with its protocol [`VERSION`]. `tgk` requires matching
//! major versions and a host minor version greater than or equal to its own; unknown message types
//! from newer minor versions are ignored. After handshake, `tgk` sends [`Init`] to create a web
//! view, or uses [`DecodeImage`] directly for standalone image decoding.

#[macro_use]
mod macros;
pub mod values;
pub mod wire;

use std::fmt;
use std::fmt::Write as _;

use self::wire::{Bytes, DecodeError};

/// Wire protocol version implemented by this build of `tgk`.
pub const VERSION: Version = Version { major: 1, minor: 5 };

/// Maximum allowed message length in bytes (including the 2-byte type code): 64 MiB.
pub const MAX_MESSAGE_LEN: u32 = 64 << 20;

/// Size of the fixed frame header (`u32 length + u16 type`) in bytes.
pub const HEADER_LEN: usize = 6;

/// Error returned when an encoded message would exceed [`MAX_MESSAGE_LEN`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TooLarge {
    /// Byte length the message would have needed.
    pub len: usize,
}

impl fmt::Display for TooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "message of {} bytes exceeds the protocol limit of {MAX_MESSAGE_LEN}",
            self.len
        )
    }
}

impl std::error::Error for TooLarge {}

fn finish_frame(out: &mut Vec<u8>, start: usize) -> Result<(), TooLarge> {
    let len = out.len() - start - 4;
    match u32::try_from(len) {
        Ok(len) if len <= MAX_MESSAGE_LEN => {
            out[start..start + 4].copy_from_slice(&len.to_le_bytes());
            Ok(())
        }
        _ => {
            out.truncate(start);
            Err(TooLarge { len })
        }
    }
}

/// Parses a 6-byte frame header and returns `(message_code, payload_len)`.
///
/// # Errors
///
/// Returns [`DecodeError::BadLength`] if the declared length is less than 2 or exceeds
/// [`MAX_MESSAGE_LEN`].
pub fn parse_header(header: [u8; HEADER_LEN]) -> Result<(u16, usize), DecodeError> {
    let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let code = u16::from_le_bytes([header[4], header[5]]);
    if !(2..=MAX_MESSAGE_LEN).contains(&len) {
        return Err(DecodeError::BadLength(len));
    }
    Ok((code, len as usize - 2))
}

wire_struct! {
    /// Wire protocol version.
    pub struct Version {
        /// Bumped on breaking wire changes.
        pub major: u16,
        /// Bumped when adding backwards-compatible messages.
        pub minor: u16,
    }
}

impl From<&Size> for tgk_core::PixelSize {
    fn from(size: &Size) -> Self {
        Self::new(size.width, size.height)
    }
}

impl From<tgk_core::PixelSize> for Size {
    fn from(size: tgk_core::PixelSize) -> Self {
        Self {
            width: size.width,
            height: size.height,
        }
    }
}

impl From<&Rect> for tgk_core::PixelRect {
    fn from(rect: &Rect) -> Self {
        Self::new(rect.x, rect.y, rect.width, rect.height)
    }
}

impl From<Alpha> for tgk_core::AlphaMode {
    fn from(alpha: Alpha) -> Self {
        match alpha {
            Alpha::Premultiplied => Self::Premultiplied,
            Alpha::Straight => Self::Straight,
        }
    }
}

impl From<tgk_core::ColorScheme> for ColorScheme {
    fn from(scheme: tgk_core::ColorScheme) -> Self {
        match scheme {
            tgk_core::ColorScheme::Light => Self::Light,
            tgk_core::ColorScheme::Dark => Self::Dark,
        }
    }
}

impl From<ConsoleLevel> for tgk_core::ConsoleLevel {
    fn from(level: ConsoleLevel) -> Self {
        match level {
            ConsoleLevel::Debug => Self::Debug,
            ConsoleLevel::Info => Self::Info,
            ConsoleLevel::Warning => Self::Warning,
            ConsoleLevel::Error => Self::Error,
        }
    }
}

impl Version {
    /// Returns `true` if a `tgk` client on `self` can talk to a host on `host` (same major
    /// version, host minor version greater than or equal to ours).
    #[must_use]
    pub fn accepts(&self, host: &Version) -> bool {
        host.major == self.major && host.minor >= self.minor
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

wire_struct! {
    /// Dimensions in device pixels.
    pub struct Size {
        /// Width in device pixels.
        pub width: u32,
        /// Height in device pixels.
        pub height: u32,
    }
}

wire_struct! {
    /// Rectangle in device pixels relative to a frame's top-left corner.
    pub struct Rect {
        /// Left coordinate.
        pub x: u32,
        /// Top coordinate.
        pub y: u32,
        /// Rectangle width.
        pub width: u32,
        /// Rectangle height.
        pub height: u32,
    }
}

wire_enum! {
    /// Preferred color scheme exposed via CSS `prefers-color-scheme`.
    pub enum ColorScheme {
        /// Light theme.
        Light = 0,
        /// Dark theme.
        Dark = 1,
    }
}

wire_enum! {
    /// Alpha representation of BGRA pixel buffers (pixels are always 4-byte BGRA on the wire).
    pub enum Alpha {
        /// Color channels are premultiplied by alpha.
        Premultiplied = 0,
        /// Color channels are unpremultiplied (straight alpha).
        Straight = 1,
    }
}

wire_enum! {
    /// Severity of a browser console message.
    pub enum ConsoleLevel {
        /// `console.debug` and `console.trace`.
        Debug = 0,
        /// `console.log`, `console.info`, and other informational logs.
        Info = 1,
        /// `console.warn`.
        Warning = 2,
        /// `console.error`, failed assertions, and uncaught exceptions/rejections.
        Error = 3,
    }
}

wire_enum! {
    /// Kind of mouse event (maps to Ladybird's `Web::MouseEvent::Type`).
    pub enum MouseEventType {
        /// Mouse button pressed.
        Down = 0,
        /// Mouse button released.
        Up = 1,
        /// Pointer moved.
        Move = 2,
        /// Pointer left the viewport.
        Leave = 3,
    }
}

wire_enum! {
    /// Kind of keyboard event.
    pub enum KeyEventType {
        /// Key pressed or auto-repeating.
        Down = 0,
        /// Key released.
        Up = 1,
    }
}

wire_enum! {
    /// Kind of JavaScript modal dialog requested by a page.
    pub enum DialogKind {
        /// `window.alert`.
        Alert = 0,
        /// `window.confirm`.
        Confirm = 1,
        /// `window.prompt`.
        Prompt = 2,
    }
}

wire_enum! {
    /// Entry kind inside a page dropdown menu.
    pub enum MenuItemKind {
        /// Selectable option.
        Choice = 0,
        /// Option group heading; following choices with `grouped == true` belong to it.
        Group = 1,
        /// Visual separator line.
        Separator = 2,
    }
}

wire_struct! {
    /// Single entry in a page-requested dropdown menu (such as an HTML `<select>`).
    pub struct MenuItem {
        /// Entry kind.
        pub kind: MenuItemKind,
        /// Option ID passed back in [`CloseMenu`].
        pub id: u32,
        /// Display label.
        pub label: String,
        /// Whether this option is currently selected.
        pub selected: bool,
        /// Whether this option is disabled.
        pub disabled: bool,
        /// Whether this choice belongs to the preceding [`MenuItemKind::Group`].
        pub grouped: bool,
    }
}

wire_struct! {
    /// Descriptor for a POSIX shared-memory frame ring created by `tgk`.
    ///
    /// Holds `slots` contiguous buffers of `slot_len` bytes each. `tgk` unlinks `name` as soon as
    /// the host confirms mapping via [`RingMapped`].
    pub struct Ring {
        /// Monotonically increasing ring generation starting at 1.
        pub generation: u32,
        /// POSIX shared-memory object name (including its leading `/`).
        pub name: String,
        /// Number of slots in the ring.
        pub slots: u32,
        /// Size of each slot in bytes.
        pub slot_len: u64,
    }
}

wire_struct! {
    /// Complete BGRA screenshot stored in a shared-memory ring slot.
    pub struct Picture {
        /// Ring generation containing the slot.
        pub generation: u32,
        /// Slot index holding the pixels.
        pub slot: u32,
        /// Image dimensions in device pixels.
        pub size: Size,
        /// Row stride in bytes.
        pub stride: u32,
        /// Alpha representation.
        pub alpha: Alpha,
        /// Device pixel ratio the screenshot was painted at.
        pub device_pixel_ratio: f64,
    }
}

messages! {
    /// Messages sent from `tgk` to `tgk-ladybird-host`.
    pub enum ToHost {
        /// Creates the headless web view and attaches `ring` for frame delivery. Sent at most once.
        0x0101 => Init {
            /// Initial viewport size in device pixels.
            viewport: Size,
            /// Device pixels per CSS pixel.
            device_pixel_ratio: f64,
            /// Preferred light/dark color scheme.
            color_scheme: ColorScheme,
            /// Maximum target frame rate in frames per second.
            max_fps: f64,
            /// Shared-memory ring for frame delivery.
            ring: Ring,
            /// Page bridge JavaScript injected after every page load.
            bridge: String,
        },
        /// Navigates the view to `url`.
        0x0102 => Navigate {
            /// Absolute URL to load.
            url: String,
        },
        /// Updates viewport dimensions or DPR, optionally switching to a larger frame ring.
        0x0103 => Resize {
            /// New viewport size in device pixels.
            viewport: Size,
            /// Device pixels per CSS pixel.
            device_pixel_ratio: f64,
            /// Replacement ring if the new size no longer fits in the current ring's slots.
            ring: Option<Ring>,
        },
        /// Updates the preferred color scheme.
        0x0104 => SetColorScheme {
            /// Preferred color scheme.
            color_scheme: ColorScheme,
        },
        /// Updates the view's visibility and keyboard focus state.
        0x0105 => SetActivity {
            /// Whether the view is visible.
            visible: bool,
            /// Whether the view has keyboard focus.
            focused: bool,
        },
        /// Updates the maximum target frame rate.
        0x0106 => SetMaxFps {
            /// Target frames per second.
            max_fps: f64,
        },
        /// Executes JavaScript in the page.
        0x0107 => RunScript {
            /// JavaScript source code.
            source: String,
        },
        /// Returns a ring slot to the host after `tgk` finishes copying its pixels.
        0x0108 => ReleaseSlot {
            /// Ring generation containing the slot.
            generation: u32,
            /// Slot index being released.
            slot: u32,
        },
        /// Requests a full redraw of the current frame with full-frame damage.
        0x0109 => RequestFullFrame {},
        /// Decodes an image file via Ladybird's sandboxed image decoder.
        ///
        /// Answered by [`ImageDecoded`] + [`ImageData`] chunks, or [`DecodeFailed`].
        0x010a => DecodeImage {
            /// Caller-assigned request ID echoed in the response.
            request: u32,
            /// Raw encoded image bytes.
            bytes: Bytes,
        },
        /// Requests a clean host shutdown.
        0x010b => Shutdown {},
        /// Loads a self-contained HTML document directly into the view.
        0x010c => LoadHtml {
            /// HTML source.
            html: String,
        },
        /// Forwards a mouse button, movement, or leave event to the page.
        0x010d => MouseInput {
            /// Event kind.
            kind: MouseEventType,
            /// X coordinate in device pixels.
            x: u32,
            /// Y coordinate in device pixels.
            y: u32,
            /// Button pressed or released (`Web::UIEvents::MouseButton`).
            button: u8,
            /// Bitmask of buttons currently held (`Web::UIEvents::MouseButton`).
            buttons: u8,
            /// Bitmask of active key modifiers (`Web::UIEvents::KeyModifier`).
            modifiers: u8,
            /// Multi-click count starting at 1.
            clicks: u32,
        },
        /// Forwards a mouse wheel or trackpad scroll event to the page.
        0x010e => WheelInput {
            /// X coordinate in device pixels.
            x: u32,
            /// Y coordinate in device pixels.
            y: u32,
            /// Horizontal scroll delta in device pixels (positive scrolls right).
            delta_x: f64,
            /// Vertical scroll delta in device pixels (positive scrolls down).
            delta_y: f64,
            /// Bitmask of active key modifiers (`Web::UIEvents::KeyModifier`).
            modifiers: u8,
        },
        /// Forwards a keyboard press or release event to the page.
        0x010f => KeyInput {
            /// Key down or key up.
            kind: KeyEventType,
            /// Ladybird key code (`Web::UIEvents::KeyCode`).
            key: u8,
            /// Bitmask of active key modifiers (`Web::UIEvents::KeyModifier`).
            modifiers: u8,
            /// Unicode code point associated with the key, or 0.
            code_point: u32,
            /// Whether this is an auto-repeat press.
            repeat: bool,
            /// Whether the key should insert text into focused inputs.
            insert_text: bool,
        },
        /// Pastes plain text at the page's caret after any earlier queued input finishes.
        0x0110 => Paste {
            /// Plain text to paste.
            text: String,
        },
        /// Responds to a pending [`DialogRequested`].
        0x0111 => CloseDialog {
            /// `Some(text)` to accept (with prompt input, or empty for alert/confirm), or `None`
            /// to cancel.
            text: Option<String>,
        },
        /// Responds to a pending [`MenuRequested`].
        0x0112 => CloseMenu {
            /// Chosen option ID, or `None` if dismissed without selecting.
            item: Option<u32>,
        },
        /// Requests the page's currently selected text; answered in order by [`SelectionReported`].
        0x0113 => ReportSelection {},
        /// Reloads the current page.
        0x0114 => Reload {},
        /// Navigates backward (`delta < 0`) or forward (`delta > 0`) in session history.
        0x0115 => Traverse {
            /// Signed step count in history.
            delta: i32,
        },
        /// Sets the persistent zoom factor for the view.
        0x0116 => SetZoom {
            /// Zoom multiplier (`1.0` = 100%).
            level: f64,
        },
        /// Requests a freshly painted document screenshot; answered by [`ScreenshotTaken`].
        0x0117 => TakeScreenshot {
            /// Caller-assigned request ID echoed in [`ScreenshotTaken`].
            request: u64,
        },
        /// Runs bridge evaluation JavaScript that produces a single reply.
        ///
        /// Unlike [`RunScript`], the host tracks one owed reply per `Evaluate` so replies are
        /// delivered even if the channel is temporarily backlogged.
        0x0118 => Evaluate {
            /// JavaScript that invokes the page bridge reply helper once.
            source: String,
        },
        /// Stops an in-progress page load; [`LoadingChanged`] signals when loading stops.
        0x0119 => Stop {},
    }
}

messages! {
    /// Messages sent from `tgk-ladybird-host` to `tgk`.
    pub enum FromHost {
        /// Startup handshake sent immediately after the host launches.
        0x0201 => Hello {
            /// Protocol version supported by this host.
            version: Version,
            /// `tgk` version the host was built from.
            host_version: String,
            /// Ladybird Git revision the host was built against.
            ladybird_revision: String,
        },
        /// Confirms the host has mapped ring `generation` so `tgk` can unlink its shm name.
        0x0202 => RingMapped {
            /// Generation of the newly mapped ring.
            generation: u32,
        },
        /// Delivers a rendered BGRA frame in a shared-memory ring slot.
        ///
        /// The host will not overwrite the slot until `tgk` sends [`ReleaseSlot`].
        0x0203 => Frame {
            /// Ring generation containing the slot.
            generation: u32,
            /// Slot index holding the frame.
            slot: u32,
            /// Frame dimensions in device pixels.
            size: Size,
            /// Row stride in bytes.
            stride: u32,
            /// Alpha representation.
            alpha: Alpha,
            /// Device pixel ratio the frame was rendered at.
            device_pixel_ratio: f64,
            /// Regions modified since the previous delivered frame.
            damage: Vec<Rect>,
        },
        /// A top-level navigation started.
        0x0204 => LoadStarted {
            /// URL being loaded.
            url: String,
        },
        /// A requested page finished loading.
        0x0205 => LoadFinished {
            /// Loaded URL.
            url: String,
        },
        /// The page's document title changed.
        0x0206 => TitleChanged {
            /// New title.
            title: String,
        },
        /// The page's current URL changed.
        0x0207 => UrlChanged {
            /// New URL.
            url: String,
        },
        /// Console output from the page (excluding internal page-bridge transport messages).
        0x0208 => Console {
            /// Severity level.
            level: ConsoleLevel,
            /// Formatted message text.
            text: String,
        },
        /// Message sent by the page bridge.
        0x0209 => PageMessage {
            /// Bridge message kind (for example, `"message"`, `"reply"`, `"rendered"`, `"error"`).
            kind: String,
            /// Payload text.
            data: String,
        },
        /// Ladybird's web content process crashed.
        0x020a => Crashed {
            /// Crash reason reported by Ladybird.
            reason: String,
        },
        /// Header for a decoded image; pixel chunks follow in order via [`ImageData`].
        0x020b => ImageDecoded {
            /// Matching [`DecodeImage`] request ID.
            request: u32,
            /// Frame dimensions in pixels.
            size: Size,
            /// Alpha representation.
            alpha: Alpha,
            /// Animation loop count (`0` means loop forever).
            loops: u32,
            /// Per-frame display duration in milliseconds (length equals frame count).
            durations: Vec<u32>,
        },
        /// Chunk of tightly packed BGRA pixels for a decoded image frame.
        0x020c => ImageData {
            /// Matching [`DecodeImage`] request ID.
            request: u32,
            /// Zero-based frame index.
            frame: u32,
            /// Byte offset within the frame.
            offset: u64,
            /// Raw BGRA pixel bytes.
            pixels: Bytes,
        },
        /// Reports that a [`DecodeImage`] request failed.
        0x020d => DecodeFailed {
            /// Matching [`DecodeImage`] request ID.
            request: u32,
            /// Failure description.
            reason: String,
        },
        /// Cursor shape requested by the page under the pointer.
        0x020e => CursorChanged {
            /// Ladybird `Gfx::StandardCursor` value (custom image cursors map to `Arrow`).
            cursor: u8,
        },
        /// Tooltip text changed (or cleared when `None`).
        0x020f => TooltipChanged {
            /// Tooltip text, if any.
            text: Option<String>,
        },
        /// Pointer entered or left a hyperlink.
        0x0210 => LinkHovered {
            /// Target URL, or `None` when no link is hovered.
            url: Option<String>,
        },
        /// The page opened a modal dialog and is waiting for [`CloseDialog`].
        0x0211 => DialogRequested {
            /// Dialog kind.
            kind: DialogKind,
            /// Prompt/alert message text.
            message: String,
            /// Initial input value for `Prompt` dialogs.
            initial: String,
        },
        /// The page opened a dropdown menu and is waiting for [`CloseMenu`].
        0x0212 => MenuRequested {
            /// Menu top-left X coordinate in device pixels.
            x: i32,
            /// Menu top-left Y coordinate in device pixels.
            y: i32,
            /// Minimum menu width in device pixels.
            min_width: u32,
            /// Flattened menu entries.
            items: Vec<MenuItem>,
        },
        /// Reply to [`ReportSelection`] with the page's currently selected text.
        0x0213 => SelectionReported {
            /// Selected text (may be empty).
            text: String,
        },
        /// The page wrote text to the clipboard.
        0x0214 => ClipboardWritten {
            /// Copied text.
            text: String,
        },
        /// User-facing status notice (such as HTML form validation feedback).
        0x0215 => Notice {
            /// Notice text.
            text: String,
        },
        /// Reply to [`TakeScreenshot`].
        ///
        /// `picture` is `None` if the page could not be painted (for example, before the first
        /// requested page commits). When `Some`, the host holds the ring slot until `tgk` sends
        /// [`ReleaseSlot`].
        0x0216 => ScreenshotTaken {
            /// Matching [`TakeScreenshot`] request ID.
            request: u64,
            /// Screenshot metadata and ring slot, if painted.
            picture: Option<Picture>,
        },
        /// Reports whether the view is currently loading a navigation.
        0x0217 => LoadingChanged {
            /// `true` while a navigation is in progress.
            loading: bool,
        },
        /// Reports whether the view can navigate backward or forward in session history.
        0x0218 => HistoryChanged {
            /// Whether back navigation is available.
            back: bool,
            /// Whether forward navigation is available.
            forward: bool,
        },
    }
}

/// Returns representative sample messages covering every protocol message type.
///
/// Used to generate cross-language golden test vectors ([`golden_vectors`]) and fuzzer seeds.
#[must_use]
pub fn samples() -> (Vec<ToHost>, Vec<FromHost>) {
    let mut to_host = to_host_samples();
    to_host.extend(to_host_input_samples());
    let mut from_host = from_host_samples();
    from_host.extend(from_host_interface_samples());
    (to_host, from_host)
}

fn to_host_samples() -> Vec<ToHost> {
    let ring = Ring {
        generation: 1,
        name: "/tgkr1x2y3z".to_owned(),
        slots: 2,
        slot_len: 6_400_000,
    };
    let viewport = Size {
        width: 1600,
        height: 1000,
    };
    vec![
        ToHost::from(Init {
            viewport: viewport.clone(),
            device_pixel_ratio: 2.0,
            color_scheme: ColorScheme::Dark,
            max_fps: 60.0,
            ring: ring.clone(),
            bridge: "window.tgk ??= {};".to_owned(),
        }),
        Navigate {
            url: "file:///tmp/chart%20%C3%A9.html".to_owned(),
        }
        .into(),
        Resize {
            viewport: Size {
                width: 3024,
                height: 1890,
            },
            device_pixel_ratio: 1.5,
            ring: Some(Ring {
                generation: 2,
                slot_len: 22_861_440,
                ..ring
            }),
        }
        .into(),
        Resize {
            viewport,
            device_pixel_ratio: 2.0,
            ring: None,
        }
        .into(),
        SetColorScheme {
            color_scheme: ColorScheme::Light,
        }
        .into(),
        SetActivity {
            visible: true,
            focused: false,
        }
        .into(),
        SetMaxFps { max_fps: 30.0 }.into(),
        RunScript {
            source: "tgk.receive({\"n\": 1});\n".to_owned(),
        }
        .into(),
        ReleaseSlot {
            generation: 2,
            slot: 1,
        }
        .into(),
        RequestFullFrame {}.into(),
        DecodeImage {
            request: 7,
            bytes: Bytes(vec![0x89, b'P', b'N', b'G', 0, 0xff]),
        }
        .into(),
        Shutdown {}.into(),
        LoadHtml {
            html: "<!doctype html><script>tgk.rendered()</script>".to_owned(),
        }
        .into(),
    ]
}

fn to_host_input_samples() -> Vec<ToHost> {
    vec![
        ToHost::from(MouseInput {
            kind: MouseEventType::Down,
            x: 812,
            y: 405,
            button: values::mouse_button::Primary,
            buttons: values::mouse_button::Primary,
            modifiers: values::key_modifier::Mod_Shift,
            clicks: 2,
        }),
        MouseInput {
            kind: MouseEventType::Leave,
            x: 0,
            y: 0,
            button: values::mouse_button::None,
            buttons: values::mouse_button::None,
            modifiers: values::key_modifier::Mod_None,
            clicks: 0,
        }
        .into(),
        WheelInput {
            x: 400,
            y: 300,
            delta_x: 0.0,
            delta_y: -34.0,
            modifiers: values::key_modifier::Mod_None,
        }
        .into(),
        KeyInput {
            kind: KeyEventType::Down,
            key: values::key_code::Key_A,
            modifiers: values::key_modifier::Mod_Shift,
            code_point: u32::from('A'),
            repeat: false,
            insert_text: true,
        }
        .into(),
        KeyInput {
            kind: KeyEventType::Up,
            key: values::key_code::Key_F5,
            modifiers: values::key_modifier::Mod_None,
            code_point: 0,
            repeat: true,
            insert_text: false,
        }
        .into(),
        Paste {
            text: "pasted ✓\n".to_owned(),
        }
        .into(),
        CloseDialog {
            text: Some("Ada".to_owned()),
        }
        .into(),
        CloseDialog { text: None }.into(),
        CloseMenu { item: Some(3) }.into(),
        CloseMenu { item: None }.into(),
        ReportSelection {}.into(),
        Reload {}.into(),
        Traverse { delta: -1 }.into(),
        SetZoom { level: 1.25 }.into(),
        TakeScreenshot { request: 42 }.into(),
        Evaluate {
            source: "window.tgk && window.tgk._evaluate(3, async () => (6 * 7\n));".to_owned(),
        }
        .into(),
        Stop {}.into(),
    ]
}

fn from_host_samples() -> Vec<FromHost> {
    vec![
        FromHost::from(Hello {
            version: VERSION,
            host_version: "0.0.0".to_owned(),
            ladybird_revision: "d0b4507d5fee022fe043912fe22a562ab470c4b8".to_owned(),
        }),
        RingMapped { generation: 1 }.into(),
        Frame {
            generation: 1,
            slot: 0,
            size: Size {
                width: 800,
                height: 600,
            },
            stride: 3200,
            alpha: Alpha::Premultiplied,
            device_pixel_ratio: 2.0,
            damage: vec![
                Rect {
                    x: 0,
                    y: 0,
                    width: 800,
                    height: 512,
                },
                Rect {
                    x: 10,
                    y: 512,
                    width: 30,
                    height: 88,
                },
            ],
        }
        .into(),
        Frame {
            generation: 3,
            slot: 1,
            size: Size {
                width: 1,
                height: 1,
            },
            stride: 4,
            alpha: Alpha::Straight,
            device_pixel_ratio: 1.0,
            damage: Vec::new(),
        }
        .into(),
        LoadStarted {
            url: "https://example.com/".to_owned(),
        }
        .into(),
        LoadFinished {
            url: "https://example.com/".to_owned(),
        }
        .into(),
        TitleChanged {
            title: "Example Domain — ✓".to_owned(),
        }
        .into(),
        UrlChanged {
            url: "https://example.com/#top".to_owned(),
        }
        .into(),
        Console {
            level: ConsoleLevel::Warning,
            text: "deprecated API".to_owned(),
        }
        .into(),
        PageMessage {
            kind: "message".to_owned(),
            data: "{\"type\":\"rendered\"}".to_owned(),
        }
        .into(),
        Crashed {
            reason: "Crashed".to_owned(),
        }
        .into(),
        ImageDecoded {
            request: 7,
            size: Size {
                width: 2,
                height: 1,
            },
            alpha: Alpha::Premultiplied,
            loops: 0,
            durations: vec![100, 40],
        }
        .into(),
        ImageData {
            request: 7,
            frame: 1,
            offset: 4,
            pixels: Bytes(vec![1, 2, 3, 255]),
        }
        .into(),
        DecodeFailed {
            request: 8,
            reason: String::new(),
        }
        .into(),
    ]
}

fn from_host_interface_samples() -> Vec<FromHost> {
    vec![
        FromHost::from(CursorChanged {
            cursor: values::standard_cursor::Hand,
        }),
        TooltipChanged {
            text: Some("Opens in a new tab".to_owned()),
        }
        .into(),
        TooltipChanged { text: None }.into(),
        LinkHovered {
            url: Some("https://www.iana.org/domains/example".to_owned()),
        }
        .into(),
        DialogRequested {
            kind: DialogKind::Prompt,
            message: "Your name?".to_owned(),
            initial: "Ada".to_owned(),
        }
        .into(),
        MenuRequested {
            x: -4,
            y: 236,
            min_width: 180,
            items: vec![
                MenuItem {
                    kind: MenuItemKind::Choice,
                    id: 1,
                    label: "Apple".to_owned(),
                    selected: true,
                    disabled: false,
                    grouped: false,
                },
                MenuItem {
                    kind: MenuItemKind::Separator,
                    id: 0,
                    label: String::new(),
                    selected: false,
                    disabled: false,
                    grouped: false,
                },
                MenuItem {
                    kind: MenuItemKind::Group,
                    id: 0,
                    label: "Citrus".to_owned(),
                    selected: false,
                    disabled: false,
                    grouped: false,
                },
                MenuItem {
                    kind: MenuItemKind::Choice,
                    id: 2,
                    label: "Lemon".to_owned(),
                    selected: false,
                    disabled: true,
                    grouped: true,
                },
            ],
        }
        .into(),
        SelectionReported {
            text: "selected text".to_owned(),
        }
        .into(),
        ClipboardWritten {
            text: "copied".to_owned(),
        }
        .into(),
        Notice {
            text: "Please fill out this field.".to_owned(),
        }
        .into(),
        ScreenshotTaken {
            request: 42,
            picture: Some(Picture {
                generation: 2,
                slot: 1,
                size: Size {
                    width: 1400,
                    height: 1050,
                },
                stride: 5600,
                alpha: Alpha::Premultiplied,
                device_pixel_ratio: 2.0,
            }),
        }
        .into(),
        ScreenshotTaken {
            request: 43,
            picture: None,
        }
        .into(),
        LoadingChanged { loading: true }.into(),
        HistoryChanged {
            back: true,
            forward: false,
        }
        .into(),
    ]
}

/// Formats [`samples`] as the golden vector file (`hosts/ladybird/tests/protocol-vectors.txt`).
///
/// Each line contains `<direction> <message_name> <hex_bytes>`.
///
/// # Panics
///
/// Panics if any sample message fails to encode.
#[must_use]
pub fn golden_vectors() -> String {
    let mut text = String::from(
        "# Golden vectors of the Ladybird host's wire protocol, generated by\n\
         # `cargo xtask gen-host-protocol` from tgk-ladybird's protocol samples. Both sides\n\
         # decode each message and encode it again to the same bytes.\n\
         # Each line: the direction, the message's name, and the framed message in hexadecimal.\n",
    );
    let (to_host, from_host) = samples();
    let lines = to_host
        .iter()
        .map(|message| ("ToHost", message.name(), encoded(|out| message.encode(out))))
        .chain(from_host.iter().map(|message| {
            (
                "FromHost",
                message.name(),
                encoded(|out| message.encode(out)),
            )
        }));
    for (direction, name, bytes) in lines {
        let _ = write!(text, "{direction} {name} ");
        for byte in bytes {
            let _ = write!(text, "{byte:02x}");
        }
        text.push('\n');
    }
    text
}

fn encoded(encode: impl FnOnce(&mut Vec<u8>) -> Result<(), TooLarge>) -> Vec<u8> {
    let mut out = Vec::new();
    encode(&mut out).expect("the samples are small");
    out
}

#[cfg(test)]
mod tests {
    use super::wire::{Reader, Type, Wire};
    use super::*;

    fn frames(mut bytes: &[u8]) -> Vec<(u16, &[u8])> {
        let mut frames = Vec::new();
        while !bytes.is_empty() {
            let header: [u8; HEADER_LEN] = bytes[..HEADER_LEN].try_into().unwrap();
            let (code, len) = parse_header(header).unwrap();
            frames.push((code, &bytes[HEADER_LEN..HEADER_LEN + len]));
            bytes = &bytes[HEADER_LEN + len..];
        }
        frames
    }

    #[test]
    fn every_sample_reads_back() {
        let (to_host, from_host) = samples();
        for message in &to_host {
            let bytes = encoded(|out| message.encode(out));
            let [(code, fields)] = frames(&bytes)[..] else {
                panic!("one frame");
            };
            assert_eq!(code, message.code());
            assert_eq!(ToHost::decode(code, fields).as_ref(), Ok(message));
        }
        for message in &from_host {
            let bytes = encoded(|out| message.encode(out));
            let [(code, fields)] = frames(&bytes)[..] else {
                panic!("one frame");
            };
            assert_eq!(FromHost::decode(code, fields).as_ref(), Ok(message));
        }
    }

    #[test]
    fn every_message_has_a_sample_and_a_distinct_code() {
        let (to_host, from_host) = samples();
        for (schema, codes) in [
            (
                ToHost::SCHEMA,
                to_host.iter().map(ToHost::code).collect::<Vec<_>>(),
            ),
            (
                FromHost::SCHEMA,
                from_host.iter().map(FromHost::code).collect(),
            ),
        ] {
            for message in schema.messages {
                assert!(
                    codes.contains(&message.code),
                    "no sample of {}",
                    message.name
                );
            }
        }
        let mut all: Vec<u16> = ToHost::SCHEMA
            .messages
            .iter()
            .chain(FromHost::SCHEMA.messages)
            .map(|message| message.code)
            .collect();
        let count = all.len();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), count, "message codes repeat");
    }

    #[test]
    fn frames_have_a_known_layout() {
        let bytes = encoded(|out| {
            FromHost::from(RingMapped {
                generation: 0x0102_0304,
            })
            .encode(out)
        });
        assert_eq!(bytes, [6, 0, 0, 0, 0x02, 0x02, 4, 3, 2, 1]);
        let bytes = encoded(|out| ToHost::from(Shutdown {}).encode(out));
        assert_eq!(bytes, [2, 0, 0, 0, 0x0b, 0x01]);
        assert_eq!(
            parse_header([1, 0, 0, 0, 0, 0]),
            Err(DecodeError::BadLength(1))
        );
        assert_eq!(
            parse_header(
                (MAX_MESSAGE_LEN + 1)
                    .to_le_bytes()
                    .into_iter()
                    .chain([0, 0])
                    .collect::<Vec<_>>()
                    .try_into()
                    .unwrap()
            ),
            Err(DecodeError::BadLength(MAX_MESSAGE_LEN + 1))
        );
    }

    #[test]
    fn invalid_messages_are_refused() {
        assert_eq!(
            ToHost::decode(0x7777, &[]),
            Err(DecodeError::UnknownType(0x7777))
        );
        assert_eq!(
            ToHost::decode(Shutdown::CODE, &[0]),
            Err(DecodeError::TrailingBytes(1))
        );
        assert_eq!(
            FromHost::decode(RingMapped::CODE, &[1, 2]),
            Err(DecodeError::Truncated)
        );
        assert_eq!(
            ToHost::decode(SetColorScheme::CODE, &[2]),
            Err(DecodeError::InvalidEnum {
                name: "ColorScheme",
                value: 2
            })
        );
    }

    #[test]
    fn oversized_messages_are_not_encoded() {
        let mut out = vec![9];
        let script = ToHost::from(RunScript {
            source: "x".repeat(MAX_MESSAGE_LEN as usize),
        });
        assert_eq!(
            script.encode(&mut out),
            Err(TooLarge {
                len: MAX_MESSAGE_LEN as usize + 6
            })
        );
        assert_eq!(out, [9], "nothing of the message is left");
    }

    #[test]
    fn the_schema_describes_the_encoding() {
        let fields = |schema: wire::DirectionSchema, name: &str| {
            schema
                .messages
                .iter()
                .find(|message| message.name == name)
                .map(|message| {
                    message
                        .fields
                        .iter()
                        .map(|field| (field.name, *field.ty))
                        .collect::<Vec<_>>()
                })
                .unwrap()
        };
        assert_eq!(
            fields(ToHost::SCHEMA, "ReleaseSlot"),
            [("generation", Type::U32), ("slot", Type::U32)]
        );
        let frame = fields(FromHost::SCHEMA, "Frame");
        assert_eq!(frame.last(), Some(&("damage", Type::List(&Rect::TYPE))));
        let Type::Struct(rect) = Rect::TYPE else {
            panic!("a struct");
        };
        assert_eq!(rect.fields.len(), 4);
        assert_eq!(Rect::MIN_LEN, 16);
        assert_eq!(
            rect.docs,
            [" Rectangle in device pixels relative to a frame's top-left corner."]
        );
        let mut reader = Reader::new(&[1, 0, 0, 0, 2, 0, 0, 0]);
        assert_eq!(
            Size::decode(&mut reader),
            Ok(Size {
                width: 1,
                height: 2
            })
        );
    }

    #[test]
    fn the_golden_vectors_are_current() {
        let file = include_str!("../../../../hosts/ladybird/tests/protocol-vectors.txt");
        assert!(
            file == golden_vectors(),
            "hosts/ladybird/tests/protocol-vectors.txt is out of date; regenerate it with `cargo \
             xtask gen-host-protocol`"
        );
    }
}
