//! Detected terminal capabilities and diagnostic reporting (`tg doctor`).

use std::ffi::OsString;
use std::fmt::{self, Write as _};
use std::time::Duration;

use tgk_core::json::Json;
use tgk_core::{CellSize, ColorScheme, PixelSize, PointerShape, Rgba8};
use tgk_protocol::kitty::Action;
use tgk_protocol::reply::{
    CellPoints, DeviceAttributes, FeatureReply, ModeState, TerminalVersion, printable,
};
use tgk_protocol::sequence::{DecMode, Framing, KeyboardFlags};

use crate::tty::{TtySource, WindowSize};

/// DEC private modes queried during startup probing, paired with their human-readable names.
pub const PROBED_MODES: [(DecMode, &str); 7] = [
    (DecMode::MOUSE_SGR_PIXELS, "pixel mouse"),
    (DecMode::SYNCHRONIZED_OUTPUT, "synchronized output"),
    (DecMode::IN_BAND_RESIZE, "in-band resize"),
    (DecMode::COLOR_SCHEME_REPORTS, "color-scheme reports"),
    (DecMode::VISIBILITY_REPORTS, "visibility reports"),
    (DecMode::FOCUS_REPORTS, "focus reports"),
    (DecMode::BRACKETED_PASTE, "bracketed paste"),
];

/// Terminal capabilities discovered by the startup probe in [`Terminal::open`].
///
/// Every field comes from live terminal responses except [`Capabilities::window`] (read from the
/// OS) and [`Capabilities::environment`]. Unanswered queries default conservatively to `None` or
/// unsupported.
///
/// [`Terminal::open`]: crate::Terminal::open
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Capabilities {
    /// Terminal name and version from `XTVERSION`.
    pub version: Option<TerminalVersion>,
    /// Primary device attributes (`DA1`). `None` indicates the terminal timed out before answering.
    pub device_attributes: Option<DeviceAttributes>,
    /// Kitty graphics protocol support and working pixel transports.
    pub graphics: Graphics,
    /// Results of `DECRQM` queries for each mode in [`PROBED_MODES`]; `None` means no reply.
    pub modes: Vec<(DecMode, Option<ModeState>)>,
    /// Kitty keyboard protocol support, or `None` if unsupported.
    pub keyboard: Option<KeyboardSupport>,
    /// `true` if the terminal answers `DECXCPR` (`CSI ? 6 n`).
    ///
    /// Terminals that do not (such as tmux and Ghostty < 1.4) fall back to standard `CPR` via
    /// [`Terminal::query_cursor_position`](crate::Terminal::query_cursor_position).
    pub extended_cursor_reports: bool,
    /// Window size reported by the kernel (`TIOCGWINSZ`).
    pub window: Option<WindowSize>,
    /// Cell size in pixels reported by the terminal (`CSI 16 t`).
    pub cell_size: Option<CellSize>,
    /// Text-area size in pixels reported by the terminal (`CSI 14 t`).
    pub text_area: Option<PixelSize>,
    /// Cell size in points and display scale reported by iTerm2 (`OSC 1337 ; ReportCellSize`).
    pub cell_points: Option<CellPoints>,
    /// Default foreground color (`OSC 10`).
    pub foreground: Option<Rgba8>,
    /// Default background color (`OSC 11`).
    pub background: Option<Rgba8>,
    /// Color scheme reported via `CSI ? 996 n`.
    ///
    /// Note that kitty derives this from its background color whereas Ghostty reports the OS
    /// appearance. Prefer [`Capabilities::content_scheme`] when styling rendered content.
    pub color_scheme: Option<ColorScheme>,
    /// Present when running inside tmux; graphics queries are then sent via passthrough to the
    /// outer terminal.
    pub tmux: Option<Tmux>,
    /// Session metadata read from environment variables.
    pub environment: Environment,
    /// Timing and tty discovery details from the probe run.
    pub probe: ProbeReport,
}

/// Kitty keyboard protocol support discovered by the probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyboardSupport {
    /// Enhancement flags accepted by the terminal.
    pub supported: KeyboardFlags,
    /// Enhancement flags already active before `tgk` opened the session.
    pub current: KeyboardFlags,
}

/// tmux multiplexer status detected by the probe.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Tmux {
    /// `true` if tmux forwards passthrough sequences (`allow-passthrough` is enabled).
    pub passthrough: bool,
    /// Outer terminal identity (`XTVERSION`) received through passthrough, if any.
    pub outer: Option<TerminalVersion>,
}

impl Tmux {
    /// Shell command to enable tmux passthrough.
    pub const PASSTHROUGH_ON: &str = "tmux set -g allow-passthrough on";
}

/// Kitty graphics protocol support broken down by transport medium.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Graphics {
    /// Inline base64 payload transport (`t=d`). Any reply confirms Kitty graphics support.
    pub inline: Transport,
    /// POSIX shared-memory transport (`t=s`).
    pub shared_memory: Transport,
    /// Auto-deleted temporary file transport (`t=t`).
    pub temp_file: Transport,
    /// Regular file transport (`t=f`).
    pub file: Transport,
    /// Supported ways to update images already stored in the terminal.
    pub updates: ImageUpdates,
    /// Actions and keys reported by Kitty graphics feature queries (`a=q,e=…`; kitty 0.50+ and
    /// iTerm2 3.7.10+). Empty if the terminal does not answer feature queries.
    pub features: Vec<FeatureReply>,
}

/// Supported image formats and in-place update commands that avoid resending full images.
///
/// The probe tests each command on a tiny undisplayed image because terminals without a feature
/// often ignore the command silently instead of returning an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each bool reflects an independent feature"
)]
pub struct ImageUpdates {
    /// Supports PNG uploads (`f=100`), including palette-indexed PNGs.
    pub png: bool,
    /// Supports overwriting part of a stored image (`a=f,r=1`).
    pub edits: bool,
    /// Supports overwriting part of a stored image with PNG data (`a=f,r=1,f=100`).
    pub png_edits: bool,
    /// Supports copying regions between frames of an image (`a=f`, then `a=c`).
    pub copies: bool,
}

impl ImageUpdates {
    /// All image update features supported (as in Ghostty 1.4 and kitty).
    pub const ALL: Self = Self {
        png: true,
        edits: true,
        png_edits: true,
        copies: true,
    };

    fn named(self) -> [(&'static str, bool); 4] {
        [
            ("PNG", self.png),
            ("partial edits", self.edits),
            ("PNG edits", self.png_edits),
            ("copies", self.copies),
        ]
    }
}

impl Graphics {
    /// Returns `true` if the terminal responded to the Kitty graphics probe.
    #[must_use]
    pub fn is_supported(&self) -> bool {
        !matches!(self.inline, Transport::NoReply | Transport::Unknown)
    }

    /// Returns `true` if shared memory or local file transports work, proving the terminal runs
    /// on the same machine.
    #[must_use]
    pub fn is_local(&self) -> bool {
        self.shared_memory.works() || self.temp_file.works() || self.file.works()
    }

    /// Returns all four transports paired with their display names, in preference order.
    #[must_use]
    pub fn transports(&self) -> [(&'static str, &Transport); 4] {
        [
            ("shared memory", &self.shared_memory),
            ("temporary file", &self.temp_file),
            ("file", &self.file),
            ("inline", &self.inline),
        ]
    }
}

/// Outcome of probing a single Kitty graphics pixel transport.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Transport {
    /// The terminal successfully loaded the probe image.
    Works,
    /// The terminal rejected the probe with an error message.
    Failed(String),
    /// Later queries were answered, so the terminal ignored this transport query.
    NoReply,
    /// The probe could not set up the transport (for example, failed to create a temp file).
    NotTried(String),
    /// The probe timed out before receiving a reply.
    Unknown,
}

impl Transport {
    /// Returns `true` if this transport succeeded.
    #[must_use]
    pub fn works(&self) -> bool {
        matches!(self, Self::Works)
    }

    fn tone(&self) -> Tone {
        match self {
            Self::Works => Tone::Good,
            Self::Failed(_) | Self::NoReply => Tone::Bad,
            Self::NotTried(_) | Self::Unknown => Tone::Plain,
        }
    }
}

impl fmt::Display for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Works => f.write_str("works"),
            Self::Failed(error) => write!(f, "failed ({error})"),
            Self::NoReply => f.write_str("no reply"),
            Self::NotTried(reason) => write!(f, "skipped ({reason})"),
            Self::Unknown => f.write_str("timed out"),
        }
    }
}

/// Diagnostic metadata about how the capability probe ran.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProbeReport {
    /// How the tty device was opened.
    pub tty: TtySource,
    /// Elapsed wall-clock time from sending the probe queries until completion or timeout.
    pub duration: Duration,
}

/// Terminal and session hints read from environment variables.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each bool reflects an independent environment variable"
)]
pub struct Environment {
    /// Value of `TERM`.
    pub term: Option<String>,
    /// Value of `TERM_PROGRAM`.
    pub term_program: Option<String>,
    /// Value of `TERM_PROGRAM_VERSION`.
    pub term_program_version: Option<String>,
    /// Value of `COLORTERM`.
    pub colorterm: Option<String>,
    /// `true` when `TMUX` is set.
    pub tmux: bool,
    /// `true` when GNU `screen` (`STY`) is set.
    pub screen: bool,
    /// `true` when running inside cmux (`CMUX_SURFACE_ID`), which embeds Ghostty but does not
    /// render images placed behind cell backgrounds.
    pub cmux: bool,
    /// `true` when running inside Herdr (`HC_TERMINAL_ID`), which embeds `libghostty-vt` and
    /// renders images in the same color space as terminal cells rather than Display P3.
    pub herdr: bool,
    /// `true` when any SSH session variable (`SSH_CONNECTION`, `SSH_CLIENT`, `SSH_TTY`) is set.
    pub ssh: bool,
}

impl Environment {
    /// Environment variable names inspected by [`Environment::from_vars`].
    pub const VARIABLES: [&str; 11] = [
        "TERM",
        "TERM_PROGRAM",
        "TERM_PROGRAM_VERSION",
        "COLORTERM",
        "TMUX",
        "STY",
        "CMUX_SURFACE_ID",
        "HC_TERMINAL_ID",
        "SSH_CONNECTION",
        "SSH_CLIENT",
        "SSH_TTY",
    ];

    /// Reads terminal environment variables from the current process.
    #[must_use]
    pub fn current() -> Self {
        Self::from_vars(|name| std::env::var_os(name))
    }

    /// Reads terminal environment variables using a custom lookup function (treating empty values
    /// as unset).
    #[must_use]
    pub fn from_vars(var: impl Fn(&str) -> Option<OsString>) -> Self {
        let text = |name: &str| {
            var(name)
                .filter(|value| !value.is_empty())
                .map(|value| printable(value.as_encoded_bytes(), 128))
        };
        let set = |name: &str| var(name).is_some_and(|value| !value.is_empty());
        Self {
            term: text("TERM"),
            term_program: text("TERM_PROGRAM"),
            term_program_version: text("TERM_PROGRAM_VERSION"),
            colorterm: text("COLORTERM"),
            tmux: set("TMUX"),
            screen: set("STY"),
            cmux: set("CMUX_SURFACE_ID"),
            herdr: set("HC_TERMINAL_ID"),
            ssh: ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
                .iter()
                .any(|name| set(name)),
        }
    }

    /// Identifies a Ghostty-based host application from environment variables alone.
    ///
    /// If both `CMUX_SURFACE_ID` and `HC_TERMINAL_ID` are set, cmux takes precedence (since
    /// `herdr-core` strips parent variables, having both means cmux was launched from Herdr).
    /// Prefer [`Capabilities::ghostty_app`], which also checks `XTVERSION`.
    #[must_use]
    pub fn ghostty_app(&self) -> Option<GhosttyApp> {
        if self.cmux {
            Some(GhosttyApp::Cmux)
        } else if self.herdr {
            Some(GhosttyApp::Herdr)
        } else {
            None
        }
    }
}

/// Application embedding Ghostty that reports itself as Ghostty in `XTVERSION` but has distinct
/// rendering quirks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum GhosttyApp {
    /// cmux (`CMUX_SURFACE_ID`): does not draw direct placements behind cell backgrounds.
    Cmux,
    /// Herdr (`HC_TERMINAL_ID`): uses `libghostty-vt` and renders images in cell color space.
    Herdr,
}

impl GhosttyApp {
    /// Returns the lowercase JSON identifier (`"cmux"` or `"herdr"`).
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::Cmux => "cmux",
            Self::Herdr => "herdr",
        }
    }
}

impl fmt::Display for GhosttyApp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Cmux => "cmux",
            Self::Herdr => "Herdr",
        })
    }
}

impl Capabilities {
    /// Returns `true` if the probe completed (received the trailing `DA1` fence reply).
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.device_attributes.is_some()
    }

    /// Returns the reported `DECRPM` state for `mode`, if it was probed and answered.
    #[must_use]
    pub fn mode(&self, mode: DecMode) -> Option<ModeState> {
        self.modes
            .iter()
            .find(|(probed, _)| *probed == mode)
            .and_then(|(_, state)| *state)
    }

    /// Returns `true` if the terminal recognized `mode`.
    #[must_use]
    pub fn supports(&self, mode: DecMode) -> bool {
        self.mode(mode).is_some_and(ModeState::is_recognized)
    }

    /// Returns the cell size from `CSI 16 t`, falling back to `TIOCGWINSZ` pixel dimensions divided
    /// by the grid size. Prefers the window size when [`Capabilities::cells_from_window`] is true.
    #[must_use]
    pub fn effective_cell_size(&self) -> Option<CellSize> {
        let window = self.window.and_then(|window| window.cell_size());
        if self.cells_from_window() {
            window.or(self.cell_size)
        } else {
            self.cell_size.or(window)
        }
    }

    /// Returns `true` if the cell size should come from the window size instead of `CSI 16 t`.
    ///
    /// iTerm2 3.7 reports `CSI 16 t` in points, which on a Retina display are half the device
    /// pixels its Kitty graphics use per cell. Its window size is already in device pixels.
    #[must_use]
    pub fn cells_from_window(&self) -> bool {
        self.names("iterm2")
    }

    /// Returns device pixels per point (in hundredths) when the terminal reports SGR-Pixels mouse
    /// positions in points, as iTerm2 does.
    #[must_use]
    pub fn mouse_point_scale(&self) -> Option<u32> {
        self.cell_points
            .filter(|_| self.names("iterm2"))
            .map(|points| points.scale)
    }

    /// Returns the cursor name to send in `OSC 22` for `shape`.
    ///
    /// Most terminals read CSS cursor names. iTerm2 reads only a fixed table of X11 cursor names
    /// in `OSC 22` and shows its own default pointer for any other name. On iTerm2, each shape
    /// uses the closest cursor in that table, falling back to the arrow for shapes without one
    /// (such as `help` and the diagonal resizes).
    #[must_use]
    pub fn pointer_name(&self, shape: PointerShape) -> &'static str {
        if !self.names("iterm2") {
            return shape.css_name();
        }
        match shape {
            PointerShape::Pointer => "hand2",
            PointerShape::Text | PointerShape::VerticalText => "xterm",
            PointerShape::Progress | PointerShape::Wait => "watch",
            // iTerm2 shows a zoom cursor for `plus`, so `Cell` uses `crosshair`.
            PointerShape::Cell | PointerShape::Crosshair => "crosshair",
            // iTerm2 shows an open hand for `fleur`.
            PointerShape::Move | PointerShape::Grab | PointerShape::Grabbing => "fleur",
            PointerShape::NoDrop | PointerShape::NotAllowed => "X_cursor",
            PointerShape::NResize => "based_arrow_up",
            PointerShape::SResize => "based_arrow_down",
            PointerShape::EResize => "right_side",
            PointerShape::WResize => "left_side",
            PointerShape::EwResize => "sb_h_double_arrow",
            PointerShape::NsResize => "sb_v_double_arrow",
            PointerShape::ZoomIn => "plus",
            PointerShape::ZoomOut => "minus",
            _ => "left_ptr",
        }
    }

    /// Estimates the display's device pixel ratio from cell height (cells >= 23 px tall indicate
    /// a 2× display; defaults to `1.0` if unknown).
    #[must_use]
    pub fn device_pixel_ratio(&self) -> f32 {
        self.effective_cell_size()
            .map_or(1.0, CellSize::device_pixel_ratio)
    }

    /// Returns `true` if running inside tmux with `allow-passthrough` disabled.
    #[must_use]
    pub fn passthrough_off(&self) -> bool {
        self.tmux.as_ref().is_some_and(|tmux| !tmux.passthrough)
    }

    /// Returns the [`Framing`] needed to deliver graphics commands to the terminal.
    #[must_use]
    pub fn framing(&self) -> Framing {
        if self.tmux.as_ref().is_some_and(|tmux| tmux.passthrough) {
            Framing::Tmux
        } else {
            Framing::Direct
        }
    }

    /// Returns the identity of the terminal actually rendering graphics (the outer terminal when
    /// running inside tmux).
    #[must_use]
    pub fn graphics_terminal(&self) -> Option<&TerminalVersion> {
        match &self.tmux {
            Some(tmux) => tmux.outer.as_ref(),
            None => self.version.as_ref(),
        }
    }

    fn names(&self, name: &str) -> bool {
        self.graphics_terminal()
            .is_some_and(|version| version.name.eq_ignore_ascii_case(name))
    }

    /// Returns the Ghostty-embedding app if both the environment variable and `XTVERSION` confirm it.
    #[must_use]
    pub fn ghostty_app(&self) -> Option<GhosttyApp> {
        self.environment
            .ghostty_app()
            .filter(|_| self.names("ghostty"))
    }

    /// Returns `true` if Ghostty's renderer draws images (which interprets image RGB as Display P3).
    ///
    /// True for Ghostty itself (directly or outside tmux) and cmux, but false for Herdr.
    #[must_use]
    pub fn drawn_by_ghostty(&self) -> bool {
        self.names("ghostty") && self.ghostty_app() != Some(GhosttyApp::Herdr)
    }

    /// Returns `true` if the terminal renders images placed below cell backgrounds
    /// (`z < -1_073_741_824`).
    ///
    /// Currently `false` in cmux. Over SSH, where cmux's environment variable is not forwarded,
    /// this also returns `false` for anything built on Ghostty 1.3 or older (including cmux).
    #[must_use]
    pub fn draws_below_cell_backgrounds(&self) -> bool {
        match self.ghostty_app() {
            Some(app) => app != GhosttyApp::Cmux,
            None => !(self.environment.ssh && self.is_built_on_old_ghostty()),
        }
    }

    /// Returns `true` if the terminal keeps showing an existing image until a chunked replacement
    /// with the same ID finishes uploading.
    ///
    /// Other terminals may clear the old image as soon as the first chunk arrives. Currently `true`
    /// for cmux and Ghostty 1.3 or older (Ghostty 1.4 clears the old image immediately).
    #[must_use]
    pub fn replaces_images_atomically(&self) -> bool {
        self.is_built_on_old_ghostty()
    }

    /// Returns `true` for Ghostty 1.3 or older and apps built on it, such as cmux.
    ///
    /// Because those apps can report any version, this checks what they all lack: editing part of
    /// an image.
    fn is_built_on_old_ghostty(&self) -> bool {
        self.names("ghostty") && !self.graphics.updates.edits
    }

    /// Returns `true` if uploads can carry the transient hint (`N=1`).
    ///
    /// kitty before 0.48 rejects commands with unknown keys, so kitty and unidentified terminals
    /// get the hint only when a feature query confirms it (kitty 0.50 and later).
    #[must_use]
    pub fn accepts_transient_hint(&self) -> bool {
        (self.graphics_terminal().is_some() && !self.names("kitty"))
            || self.graphics.features.iter().any(|reply| {
                reply.action == Action::TransmitAndDisplay && reply.supports(b'N', "1")
            })
    }

    /// Returns `true` if partial image edits (`a=f`) need the
    /// [`FrameEdit::for_old_kitty`](tgk_protocol::kitty::FrameEdit::for_old_kitty) workaround.
    ///
    /// Matches kitty versions that do not answer feature queries (added in 0.50). This includes
    /// kitty 0.49, which does not need the extra keys but ignores them.
    #[must_use]
    pub fn edits_like_old_kitty(&self) -> bool {
        self.names("kitty") && self.graphics.features.is_empty()
    }

    /// Returns the light/dark color scheme that rendered content should match.
    ///
    /// Derived from the actual background color when known, falling back to the terminal's
    /// reported scheme.
    #[must_use]
    pub fn content_scheme(&self) -> Option<ColorScheme> {
        self.background
            .map(ColorScheme::for_background)
            .or(self.color_scheme)
    }

    /// Serializes these capabilities to JSON for `tg doctor --json` and diagnostic logs.
    #[must_use]
    pub fn to_json(&self) -> Json {
        let size =
            |size: Option<PixelSize>| {
                Json::from(size.map(|size| {
                    Json::object([("width_px", size.width), ("height_px", size.height)])
                }))
            };
        Json::object([
            (
                "identity",
                Json::from(self.version.as_ref().map(version_json)),
            ),
            (
                "ghostty_app",
                Json::from(self.ghostty_app().map(GhosttyApp::key)),
            ),
            (
                "device_attributes",
                Json::from(
                    self.device_attributes
                        .as_ref()
                        .map(|attributes| attributes.params().to_vec()),
                ),
            ),
            ("graphics", self.graphics.to_json()),
            ("modes", self.modes_json()),
            (
                "keyboard",
                Json::from(self.keyboard.map(|keyboard| {
                    Json::object([
                        ("supported_flags", keyboard.supported.bits()),
                        ("current_flags", keyboard.current.bits()),
                    ])
                })),
            ),
            (
                "extended_cursor_reports",
                Json::from(self.extended_cursor_reports),
            ),
            (
                "window",
                Json::from(self.window.map(|window| {
                    Json::object([
                        ("cols", Json::from(window.grid.cols)),
                        ("rows", Json::from(window.grid.rows)),
                        ("pixels", size(window.pixels)),
                    ])
                })),
            ),
            ("cell", size(self.cell_size.map(CellSize::as_pixels))),
            ("text_area", size(self.text_area)),
            ("cell_points", Json::from(self.cell_points.map(points_json))),
            ("device_pixel_ratio", Json::from(self.device_pixel_ratio())),
            (
                "colors",
                Json::object([
                    (
                        "foreground",
                        Json::from(self.foreground.map(|c| c.to_string())),
                    ),
                    (
                        "background",
                        Json::from(self.background.map(|c| c.to_string())),
                    ),
                    (
                        "content_scheme",
                        Json::from(self.content_scheme().map(|s| s.to_string())),
                    ),
                    (
                        "reported_scheme",
                        Json::from(self.color_scheme.map(|s| s.to_string())),
                    ),
                ]),
            ),
            (
                "tmux",
                Json::from(self.tmux.as_ref().map(|tmux| {
                    Json::object([
                        ("passthrough", Json::from(tmux.passthrough)),
                        ("outer", Json::from(tmux.outer.as_ref().map(version_json))),
                    ])
                })),
            ),
            ("environment", self.environment.to_json()),
            (
                "probe",
                Json::object([
                    ("complete", Json::from(self.is_complete())),
                    ("milliseconds", Json::milliseconds(self.probe.duration)),
                    ("tty", Json::from(tty_source_name(self.probe.tty))),
                ]),
            ),
        ])
    }

    fn modes_json(&self) -> Json {
        Json::array(self.modes.iter().map(|(mode, state)| {
            Json::object([
                ("mode", Json::from(mode.number())),
                ("name", Json::from(mode_name(*mode))),
                ("state", Json::from(state.map(mode_state_name))),
            ])
        }))
    }
}

impl Graphics {
    fn to_json(&self) -> Json {
        let transport = |transport: &Transport| {
            let (status, detail) = match transport {
                Transport::Works => ("works", None),
                Transport::Failed(error) => ("fails", Some(error.clone())),
                Transport::NoReply => ("no reply", None),
                Transport::NotTried(reason) => ("not tried", Some(reason.clone())),
                Transport::Unknown => ("unknown", None),
            };
            Json::object([
                ("status", Json::from(status)),
                ("detail", Json::from(detail)),
            ])
        };
        let features = Json::array(self.features.iter().map(|feature| {
            let keys = feature
                .keys
                .iter()
                .map(|(key, value)| (char::from(*key).to_string(), Json::from(value.as_str())));
            Json::object([
                (
                    "action",
                    Json::from(char::from(feature.action.code()).to_string()),
                ),
                ("keys", Json::Object(keys.collect())),
            ])
        }));
        Json::object([
            ("supported", Json::from(self.is_supported())),
            ("local", Json::from(self.is_local())),
            (
                "transports",
                Json::object([
                    ("shared_memory", transport(&self.shared_memory)),
                    ("temporary_file", transport(&self.temp_file)),
                    ("file", transport(&self.file)),
                    ("inline", transport(&self.inline)),
                ]),
            ),
            (
                "updates",
                Json::object([
                    ("png", self.updates.png),
                    ("edits", self.updates.edits),
                    ("png_edits", self.updates.png_edits),
                    ("copies", self.updates.copies),
                ]),
            ),
            ("feature_queries", features),
        ])
    }
}

impl Environment {
    fn to_json(&self) -> Json {
        Json::object([
            ("term", Json::from(self.term.clone())),
            ("term_program", Json::from(self.term_program.clone())),
            (
                "term_program_version",
                Json::from(self.term_program_version.clone()),
            ),
            ("colorterm", Json::from(self.colorterm.clone())),
            ("tmux", Json::from(self.tmux)),
            ("screen", Json::from(self.screen)),
            ("cmux", Json::from(self.cmux)),
            ("herdr", Json::from(self.herdr)),
            ("ssh", Json::from(self.ssh)),
        ])
    }
}

fn version_json(version: &TerminalVersion) -> Json {
    Json::object([
        ("name", Json::from(version.name.as_str())),
        ("version", Json::from(version.version.as_deref())),
    ])
}

fn points_json(points: CellPoints) -> Json {
    let value = |hundredths: u32| Json::from(f64::from(hundredths) / 100.0);
    Json::object([
        ("width_pt", value(points.width)),
        ("height_pt", value(points.height)),
        ("scale", value(points.scale)),
    ])
}

fn mode_name(mode: DecMode) -> &'static str {
    PROBED_MODES
        .iter()
        .find(|(probed, _)| *probed == mode)
        .map_or("", |(_, name)| name)
}

fn mode_state_name(state: ModeState) -> &'static str {
    match state {
        ModeState::NotRecognized => "not recognized",
        ModeState::Set => "set",
        ModeState::Reset => "reset",
        ModeState::PermanentlySet => "permanently set",
        ModeState::PermanentlyReset => "permanently reset",
    }
}

fn check_mark(supported: Option<bool>) -> (Tone, String) {
    let (tone, mark) = match supported {
        Some(true) => (Tone::Good, "✓"),
        Some(false) => (Tone::Bad, "✗"),
        None => (Tone::Plain, "?"),
    };
    (tone, mark.to_owned())
}

fn tty_source_name(source: TtySource) -> &'static str {
    match source {
        TtySource::StandardStream => "standard stream",
        TtySource::DevTty => "/dev/tty",
        TtySource::Unattached => "standard input and output, no controlling terminal",
    }
}

const LABEL: usize = 18;

/// Semantic style role for a piece of a [`Report`] (used by `tg doctor` to colorize output).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Tone {
    /// Default unstyled text.
    Plain,
    /// Row label in the left column.
    Label,
    /// Healthy or supported capability (e.g., a working transport or recognized mode).
    Good,
    /// Failure, missing feature, or blocking configuration (e.g., tmux passthrough disabled).
    Bad,
    /// Shell command suggested to the user.
    Command,
}

/// Structured, human-readable diagnostic report rendered by `tg doctor`.
///
/// Each line pairs an aligned label with styled [`Tone`] runs. [`fmt::Display`] formats it as
/// plain text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// Non-empty contiguous runs coalesced by [`Tone`].
    pieces: Vec<(Tone, String)>,
}

impl Report {
    /// Appends a line with `label` padded to the label column followed by styled `value` pieces.
    ///
    /// Pass an empty `label` for continuation lines. Leading spaces in `label` remain [`Tone::Plain`].
    pub fn line<S: AsRef<str>>(&mut self, label: &str, value: impl IntoIterator<Item = (Tone, S)>) {
        let text = label.trim_start();
        self.push(Tone::Plain, &label[..label.len() - text.len()]);
        self.push(Tone::Label, text);
        let padding = LABEL.saturating_sub(label.chars().count()).max(1);
        self.push(Tone::Plain, &" ".repeat(padding));
        for (tone, piece) in value {
            self.push(tone, piece.as_ref());
        }
        self.push(Tone::Plain, "\n");
    }

    /// Appends a line whose value is unstyled plain text.
    pub fn plain_line(&mut self, label: &str, value: &str) {
        self.line(label, [(Tone::Plain, value)]);
    }

    /// Iterates over the coalesced `(Tone, &str)` runs that make up this report.
    pub fn pieces(&self) -> impl Iterator<Item = (Tone, &str)> {
        self.pieces
            .iter()
            .map(|(tone, text)| (*tone, text.as_str()))
    }

    fn push(&mut self, tone: Tone, text: &str) {
        if text.is_empty() {
            return;
        }
        match self.pieces.last_mut() {
            Some((last, run)) if *last == tone => run.push_str(text),
            _ => self.pieces.push((tone, text.to_owned())),
        }
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.pieces().try_for_each(|(_, text)| f.write_str(text))
    }
}

impl fmt::Display for Capabilities {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.report().fmt(f)
    }
}

impl Capabilities {
    /// Builds the structured human-readable diagnostic report printed by `tg doctor`.
    #[must_use]
    pub fn report(&self) -> Report {
        let mut report = Report::default();
        let shown = |version: &TerminalVersion| match self.ghostty_app() {
            Some(app) => format!("{app} ({version})"),
            None => version.to_string(),
        };
        let mut terminal = match &self.version {
            Some(tmux) if self.tmux.is_some() => tmux.to_string(),
            Some(version) => shown(version),
            None => "unknown (no XTVERSION reply)".to_owned(),
        };
        match &self.tmux {
            Some(Tmux {
                outer: Some(outer), ..
            }) => {
                let _ = write!(terminal, ", in {}", shown(outer));
            }
            Some(Tmux {
                passthrough: true,
                outer: None,
            }) => terminal.push_str(", in an unidentified terminal"),
            _ => {}
        }
        report.plain_line("Terminal", &terminal);
        if !self.is_complete() {
            report.line(
                "",
                [
                    (Tone::Bad, "terminal did not respond in time"),
                    (Tone::Plain, " — the rest of this report may be incomplete"),
                ],
            );
        }
        self.report_graphics(&mut report);
        self.report_modes(&mut report);
        let keyboard = match self.keyboard {
            Some(KeyboardSupport { supported, current }) => {
                let flags = if supported == KeyboardFlags::ALL {
                    format!("all flags: {}", supported.bits())
                } else {
                    format!("flags {}/{}", supported.bits(), KeyboardFlags::ALL.bits())
                };
                format!(
                    "Kitty keyboard protocol ({flags}; currently {})",
                    current.bits()
                )
            }
            None => "legacy encoding only".to_owned(),
        };
        report.plain_line("Keyboard", &keyboard);
        self.report_size(&mut report);
        self.report_colors(&mut report);
        self.report_session(&mut report);
        let probe = format!(
            "{:.1} ms via {}",
            self.probe.duration.as_secs_f64() * 1000.0,
            tty_source_name(self.probe.tty)
        );
        report.plain_line("Probe", &probe);
        report
    }

    fn report_graphics(&self, report: &mut Report) {
        let graphics = &self.graphics;
        if self.passthrough_off() {
            report.line(
                "Graphics",
                [(Tone::Bad, "blocked by tmux (allow-passthrough is off)")],
            );
            report.line(
                "",
                [
                    (Tone::Plain, "enable it with `"),
                    (Tone::Command, Tmux::PASSTHROUGH_ON),
                    (Tone::Plain, "` (and add it to ~/.tmux.conf)"),
                ],
            );
            return;
        }
        if !graphics.is_supported() {
            report.line(
                "Graphics",
                [(Tone::Bad, "Kitty graphics protocol not supported")],
            );
            return;
        }
        let through = if self.tmux.is_some() {
            "Kitty graphics protocol (via tmux)"
        } else {
            "Kitty graphics protocol"
        };
        report.plain_line("Graphics", through);
        for (name, transport) in graphics.transports() {
            report.line(
                &format!("  {name}"),
                [(transport.tone(), transport.to_string())],
            );
        }
        let mut updates = Vec::new();
        for (name, works) in graphics.updates.named() {
            let separator = if updates.is_empty() { "" } else { ", " };
            updates.push((Tone::Plain, format!("{separator}{name} ")));
            updates.push(check_mark(Some(works)));
        }
        report.line("  image updates", updates);
        let mut features = String::new();
        for feature in &graphics.features {
            let separator = if features.is_empty() { "" } else { ", " };
            let action = char::from(feature.action.code());
            let _ = write!(features, "{separator}a={action}");
            for (key, value) in &feature.keys {
                let _ = write!(features, " {}={value}", char::from(*key));
            }
        }
        let features = if features.is_empty() {
            "not supported".to_owned()
        } else {
            format!("supported ({features})")
        };
        report.plain_line("  feature queries", &features);
    }

    fn report_modes(&self, report: &mut Report) {
        for (index, chunk) in self.modes.chunks(3).enumerate() {
            let mut value = Vec::new();
            for (mode, state) in chunk {
                let separator = if value.is_empty() { "" } else { ", " };
                let name = format!("{separator}{} ({mode}) ", mode_name(*mode));
                value.push((Tone::Plain, name));
                value.push(check_mark(state.map(ModeState::is_recognized)));
            }
            report.line(if index == 0 { "Modes" } else { "" }, value);
        }
    }

    fn report_size(&self, report: &mut Report) {
        let mut size = match self.window {
            Some(window) => format!("{} cells", window.grid),
            None => "unknown".to_owned(),
        };
        match (self.cell_size, self.effective_cell_size()) {
            (Some(reported), Some(cell)) if reported != cell => {
                let _ = write!(
                    size,
                    ", cell {cell} (from window size; terminal reported {reported})"
                );
            }
            (Some(cell), _) => {
                let _ = write!(size, ", cell {cell}");
            }
            (None, Some(cell)) => {
                let _ = write!(size, ", cell {cell} (estimated from window size)");
            }
            (None, None) => size.push_str(", cell size unknown"),
        }
        if let Some(area) = self.text_area {
            let _ = write!(size, ", text area {area} px");
        }
        report.plain_line("Size", &size);
        let basis = if self.effective_cell_size().is_some() {
            "estimated from cell height"
        } else {
            "cell size unknown"
        };
        report.plain_line(
            "Pixel ratio",
            &format!("{} ({basis})", self.device_pixel_ratio()),
        );
    }

    fn report_colors(&self, report: &mut Report) {
        let color =
            |color: Option<Rgba8>| color.map_or_else(|| "unknown".to_owned(), |c| c.to_string());
        let mut colors = format!(
            "foreground {}, background {}",
            color(self.foreground),
            color(self.background)
        );
        if let Some(background) = self.background {
            let _ = write!(colors, " ({})", ColorScheme::for_background(background));
        }
        if let Some(scheme) = self.color_scheme {
            let _ = write!(colors, ", reported scheme {scheme}");
        }
        report.plain_line("Colors", &colors);
    }

    fn report_session(&self, report: &mut Report) {
        let environment = &self.environment;
        let mut session = Vec::new();
        if let Some(term) = &environment.term {
            session.push(format!("TERM={term}"));
        }
        if let Some(program) = &environment.term_program {
            let version = environment.term_program_version.as_deref().unwrap_or("");
            session.push(
                format!("TERM_PROGRAM={program} {version}")
                    .trim_end()
                    .to_owned(),
            );
        }
        if environment.tmux {
            session.push("tmux".to_owned());
        }
        if environment.screen {
            session.push("GNU screen".to_owned());
        }
        if environment.cmux {
            session.push("cmux".to_owned());
        }
        if environment.herdr {
            session.push("Herdr".to_owned());
        }
        let closed = self.passthrough_off();
        let locality = match (self.graphics.is_local(), environment.ssh) {
            (true, _) => "local",
            _ if closed => "behind tmux (passthrough off)",
            (false, true) => "remote (SSH)",
            (false, false) => "remote or sandboxed (no shared memory or file access)",
        };
        session.push(locality.to_owned());
        report.plain_line("Session", &session.join(", "));
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use tgk_core::GridSize;

    #[test]
    fn environments_read_exactly_their_variables() {
        let read = RefCell::new(Vec::new());
        let _ = Environment::from_vars(|name| {
            read.borrow_mut().push(name.to_owned());
            None
        });
        let mut read = read.into_inner();
        read.sort();
        read.dedup();
        let mut expected = Environment::VARIABLES.map(str::to_owned).to_vec();
        expected.sort();
        assert_eq!(read, expected);
    }

    /// Ghostty 1.4 on a Retina display, as the probe finds it.
    pub(crate) fn ghostty() -> Capabilities {
        Capabilities {
            version: Some(TerminalVersion {
                name: "ghostty".into(),
                version: Some("1.4.0".into()),
            }),
            device_attributes: Some(DeviceAttributes::new(&[62, 22, 52])),
            graphics: Graphics {
                inline: Transport::Works,
                shared_memory: Transport::Works,
                temp_file: Transport::Works,
                file: Transport::Works,
                updates: ImageUpdates::ALL,
                features: Vec::new(),
            },
            modes: PROBED_MODES
                .iter()
                .map(|(mode, _)| (*mode, Some(ModeState::Reset)))
                .collect(),
            keyboard: Some(KeyboardSupport {
                supported: KeyboardFlags::from_bits(31),
                current: KeyboardFlags::NONE,
            }),
            extended_cursor_reports: true,
            window: Some(WindowSize {
                grid: GridSize::new(200, 56),
                pixels: Some(PixelSize::new(3200, 1904)),
            }),
            cell_size: Some(CellSize::new(16, 34)),
            text_area: Some(PixelSize::new(3200, 1904)),
            cell_points: None,
            foreground: Some(Rgba8::opaque(0xc5, 0xc8, 0xc6)),
            background: Some(Rgba8::opaque(0x1d, 0x1f, 0x21)),
            color_scheme: Some(ColorScheme::Dark),
            tmux: None,
            environment: Environment::from_vars(|name| match name {
                "TERM" => Some("xterm-ghostty".into()),
                "TERM_PROGRAM" => Some("ghostty".into()),
                "TERM_PROGRAM_VERSION" => Some("1.4.0".into()),
                _ => None,
            }),
            probe: ProbeReport {
                tty: TtySource::StandardStream,
                duration: Duration::from_micros(3_200),
            },
        }
    }

    #[test]
    fn derived_values() {
        let mut capabilities = ghostty();
        assert!(capabilities.is_complete());
        assert!(capabilities.graphics.is_supported() && capabilities.graphics.is_local());
        assert!(capabilities.supports(DecMode::SYNCHRONIZED_OUTPUT));
        assert!(
            !capabilities.supports(DecMode::ALTERNATE_SCREEN),
            "not probed"
        );
        assert_eq!(capabilities.device_pixel_ratio(), 2.0);
        // kitty's default font on a 2× display, and Ghostty's on a 1× one at 96 dpi.
        capabilities.cell_size = Some(CellSize::new(14, 25));
        assert_eq!(capabilities.device_pixel_ratio(), 2.0);
        capabilities.cell_size = Some(CellSize::new(10, 21));
        assert_eq!(capabilities.device_pixel_ratio(), 1.0);
        capabilities.cell_size = None;
        assert_eq!(
            capabilities.effective_cell_size(),
            Some(CellSize::new(16, 34))
        );
        capabilities.window = None;
        assert_eq!(capabilities.device_pixel_ratio(), 1.0);
        // Ghostty reports the system's scheme; the background decides.
        capabilities.color_scheme = Some(ColorScheme::Light);
        assert_eq!(capabilities.content_scheme(), Some(ColorScheme::Dark));
        capabilities.background = None;
        assert_eq!(capabilities.content_scheme(), Some(ColorScheme::Light));
        capabilities.graphics.shared_memory = Transport::Failed("EBADF".into());
        capabilities.graphics.temp_file = Transport::NoReply;
        capabilities.graphics.file = Transport::NotTried("no temp dir".into());
        assert!(!capabilities.graphics.is_local());
        capabilities.graphics.inline = Transport::NoReply;
        assert!(!capabilities.graphics.is_supported());
    }

    #[test]
    fn iterm2_cells_come_from_the_window_size() {
        // iTerm2 3.7.9 on Retina reports `CSI 16 t` in points (7×17), not device pixels (14×34).
        let mut capabilities = ghostty();
        let iterm2 = TerminalVersion {
            name: "iTerm2".into(),
            version: Some("3.7.9".into()),
        };
        capabilities.version = Some(iterm2.clone());
        capabilities.window = Some(WindowSize::from_kernel(80, 25, 1120, 850));
        capabilities.cell_size = Some(CellSize::new(7, 17));
        assert!(capabilities.cells_from_window());
        assert_eq!(
            capabilities.effective_cell_size(),
            Some(CellSize::new(14, 34))
        );
        assert_eq!(capabilities.device_pixel_ratio(), 2.0);
        // Mouse scaling stays off until iTerm2 reports its display scale.
        assert_eq!(capabilities.mouse_point_scale(), None);
        capabilities.cell_points = Some(CellPoints {
            width: 700,
            height: 1700,
            scale: 200,
        });
        assert_eq!(capabilities.mouse_point_scale(), Some(200));
        let json = capabilities.to_json().to_string();
        assert!(
            json.contains(r#""cell_points":{"width_pt":7,"height_pt":17,"scale":2}"#),
            "{json}"
        );
        // Fall back to CSI 16 t when the window size has no pixel dimensions.
        capabilities.window = Some(WindowSize::from_kernel(80, 25, 0, 0));
        assert_eq!(
            capabilities.effective_cell_size(),
            Some(CellSize::new(7, 17))
        );
        // Inside tmux, check the outer terminal.
        capabilities.window = Some(WindowSize::from_kernel(80, 25, 1120, 850));
        capabilities.version = Some(TerminalVersion {
            name: "tmux".into(),
            version: Some("3.8".into()),
        });
        capabilities.tmux = Some(Tmux {
            passthrough: true,
            outer: Some(iterm2),
        });
        assert_eq!(
            capabilities.effective_cell_size(),
            Some(CellSize::new(14, 34))
        );
        capabilities.tmux = None;
        assert!(!capabilities.cells_from_window());
        assert_eq!(
            capabilities.effective_cell_size(),
            Some(CellSize::new(7, 17))
        );
        // Non-iTerm2 terminals do not scale mouse positions even when cell_points is set.
        assert_eq!(capabilities.mouse_point_scale(), None);
    }

    #[test]
    fn iterm2_reads_x11_pointer_names() {
        let mut capabilities = ghostty();
        assert_eq!(capabilities.pointer_name(PointerShape::Pointer), "pointer");
        capabilities.version = Some(TerminalVersion {
            name: "iTerm2".into(),
            version: Some("3.7.10".into()),
        });
        assert_eq!(capabilities.pointer_name(PointerShape::Pointer), "hand2");
        assert_eq!(capabilities.pointer_name(PointerShape::Text), "xterm");
        // Names iTerm2 3.7.10 shows a cursor for, from `-[PTYSession screenSetPointerShape:]` in
        // iTerm2's source.
        let known = "X_cursor arrow based_arrow_down based_arrow_up cross cross_reverse crosshair \
                     fleur hand1 hand2 left_ptr left_side minus plus right_side sb_h_double_arrow \
                     sb_left_arrow sb_right_arrow sb_up_arrow sb_v_double_arrow tcross watch xterm";
        for shape in PointerShape::ALL {
            let name = capabilities.pointer_name(shape);
            assert!(
                known.split(' ').any(|known| known == name),
                "{shape}: {name}"
            );
        }
    }

    #[test]
    fn report_of_a_silent_terminal() {
        let mut capabilities = ghostty();
        capabilities.version = None;
        capabilities.device_attributes = None;
        capabilities.graphics = Graphics {
            inline: Transport::Unknown,
            shared_memory: Transport::Unknown,
            temp_file: Transport::NotTried("no temporary directory".into()),
            file: Transport::Unknown,
            updates: ImageUpdates::default(),
            features: Vec::new(),
        };
        capabilities.modes = PROBED_MODES.iter().map(|(mode, _)| (*mode, None)).collect();
        capabilities.keyboard = None;
        capabilities.cell_size = None;
        capabilities.text_area = None;
        capabilities.foreground = None;
        capabilities.background = None;
        capabilities.color_scheme = None;
        capabilities.environment = Environment::default();
        let report = capabilities.to_string();
        assert!(
            report.starts_with(
                "Terminal          unknown (no XTVERSION reply)\n                  terminal did not \
                 respond in time — the rest of this report may be incomplete\nGraphics          \
                 Kitty graphics protocol not supported\nModes             pixel mouse (1016) ?,"
            ),
            "{report}"
        );
        assert!(
            report.contains("Keyboard          legacy encoding only\n"),
            "{report}"
        );
        assert!(
            report.contains("cell 16×34 px (estimated from window size)"),
            "{report}"
        );
        assert!(
            report.contains("Colors            foreground unknown, background unknown\n"),
            "{report}"
        );
        assert!(
            report.contains(
                "Session           remote or sandboxed (no shared memory or file access)\n"
            ),
            "{report}"
        );
    }

    /// `report` with each piece that is not plain written as `[tone:text]`.
    fn toned(report: &Report) -> String {
        report
            .pieces()
            .map(|(tone, text)| match tone {
                Tone::Plain => text.to_owned(),
                Tone::Label => format!("[label:{text}]"),
                Tone::Good => format!("[good:{text}]"),
                Tone::Bad => format!("[bad:{text}]"),
                Tone::Command => format!("[command:{text}]"),
            })
            .collect()
    }

    #[test]
    fn reports_lay_out_their_pieces_in_runs() {
        let mut report = Report::default();
        report.line(
            "  Label",
            [
                (Tone::Plain, "a"),
                (Tone::Plain, ""),
                (Tone::Plain, "b"),
                (Tone::Good, "c"),
            ],
        );
        report.line("", [(Tone::Bad, "d")]);
        report.plain_line("Exactly 18 columns", "e");
        assert_eq!(
            report.pieces().collect::<Vec<_>>(),
            [
                (Tone::Plain, "  "),
                (Tone::Label, "Label"),
                (Tone::Plain, "           ab"),
                (Tone::Good, "c"),
                (Tone::Plain, "\n                  "),
                (Tone::Bad, "d"),
                (Tone::Plain, "\n"),
                (Tone::Label, "Exactly 18 columns"),
                (Tone::Plain, " e\n"),
            ]
        );
        assert_eq!(
            report.to_string(),
            "  Label           abc\n                  d\nExactly 18 columns e\n"
        );
    }

    #[test]
    fn report_for_people() {
        let mut capabilities = ghostty();
        assert_eq!(
            toned(&capabilities.report()),
            "\
[label:Terminal]          ghostty 1.4.0
[label:Graphics]          Kitty graphics protocol
  [label:shared memory]   [good:works]
  [label:temporary file]  [good:works]
  [label:file]            [good:works]
  [label:inline]          [good:works]
  [label:image updates]   PNG [good:✓], partial edits [good:✓], PNG edits [good:✓], copies [good:✓]
  [label:feature queries] not supported
[label:Modes]             pixel mouse (1016) [good:✓], synchronized output (2026) [good:✓], in-band resize (2048) [good:✓]
                  color-scheme reports (2031) [good:✓], visibility reports (2033) [good:✓], focus reports (1004) [good:✓]
                  bracketed paste (2004) [good:✓]
[label:Keyboard]          Kitty keyboard protocol (all flags: 31; currently 0)
[label:Size]              200×56 cells, cell 16×34 px, text area 3200×1904 px
[label:Pixel ratio]       2 (estimated from cell height)
[label:Colors]            foreground #c5c8c6, background #1d1f21 (dark), reported scheme dark
[label:Session]           TERM=xterm-ghostty, TERM_PROGRAM=ghostty 1.4.0, local
[label:Probe]             3.2 ms via standard stream
"
        );
        capabilities.device_attributes = None;
        capabilities.graphics.shared_memory = Transport::Failed("EBADF".into());
        capabilities.graphics.temp_file = Transport::NoReply;
        capabilities.graphics.file = Transport::NotTried("no temporary directory".into());
        capabilities.graphics.updates = ImageUpdates {
            png: true,
            ..ImageUpdates::default()
        };
        capabilities.modes[0].1 = Some(ModeState::NotRecognized);
        capabilities.modes[1].1 = None;
        let report = toned(&capabilities.report());
        for line in [
            "\n  [label:image updates]   PNG [good:✓], partial edits [bad:✗], PNG edits [bad:✗], \
             copies [bad:✗]\n",
            "\n                  [bad:terminal did not respond in time] — the rest of this \
             report may be incomplete\n",
            "\n  [label:shared memory]   [bad:failed (EBADF)]\n",
            "\n  [label:temporary file]  [bad:no reply]\n",
            "\n  [label:file]            skipped (no temporary directory)\n",
            "\n[label:Modes]             pixel mouse (1016) [bad:✗], synchronized output (2026) ?, \
             in-band resize (2048) [good:✓]\n",
        ] {
            assert!(report.contains(line), "{line:?} not in {report}");
        }
        capabilities.graphics.inline = Transport::NoReply;
        let report = toned(&capabilities.report());
        assert!(
            report.contains(
                "\n[label:Graphics]          [bad:Kitty graphics protocol not supported]\n"
            ),
            "{report}"
        );
        capabilities.tmux = Some(Tmux {
            passthrough: false,
            outer: None,
        });
        let report = toned(&capabilities.report());
        assert!(
            report.contains(
                "\n[label:Graphics]          [bad:blocked by tmux (allow-passthrough is off)]\n\
                 \x20                 enable it with `[command:tmux set -g \
                 allow-passthrough on]` (and add it to ~/.tmux.conf)\n"
            ),
            "{report}"
        );
    }

    #[test]
    fn json() {
        let mut capabilities = ghostty();
        let feature = |action, key: u8, value: &str| FeatureReply {
            action,
            keys: vec![(key, value.into())],
        };
        capabilities.graphics.features = vec![
            feature(Action::TransmitAndDisplay, b'f', "100"),
            feature(Action::Frame, b'r', "1"),
        ];
        let report = capabilities.to_string();
        assert!(
            report.contains("\n  feature queries supported (a=T f=100, a=f r=1)\n"),
            "{report}"
        );
        let json = capabilities.to_json().to_string();
        for part in [
            r#""identity":{"name":"ghostty","version":"1.4.0"}"#,
            r#""ghostty_app":null"#,
            r#""device_attributes":[62,22,52]"#,
            r#""shared_memory":{"status":"works","detail":null}"#,
            r#""updates":{"png":true,"edits":true,"png_edits":true,"copies":true}"#,
            r#""feature_queries":[{"action":"T","keys":{"f":"100"}},{"action":"f","keys":{"r":"1"}}]"#,
            r#"{"mode":2026,"name":"synchronized output","state":"reset"}"#,
            r#""keyboard":{"supported_flags":31,"current_flags":0}"#,
            r#""extended_cursor_reports":true"#,
            r#""cell":{"width_px":16,"height_px":34}"#,
            r#""device_pixel_ratio":2"#,
            r##""colors":{"foreground":"#c5c8c6","background":"#1d1f21","content_scheme":"dark","reported_scheme":"dark"}"##,
            r#""tmux":false"#,
            r#""cmux":false"#,
            r#""herdr":false"#,
            r#""probe":{"complete":true,"milliseconds":3.2,"tty":"standard stream"}"#,
        ] {
            assert!(json.contains(part), "{part} not in {json}");
        }
    }

    #[test]
    fn environment() {
        let environment = Environment::from_vars(|name| match name {
            "TMUX" => Some("/tmp/tmux-501/default,1,0".into()),
            "SSH_TTY" => Some("/dev/ttys001".into()),
            "TERM" => Some("screen\u{1b}[2J".into()),
            "STY" => Some(OsString::new()),
            "HC_TERMINAL_ID" => Some("t7".into()),
            _ => None,
        });
        assert!(environment.tmux && environment.ssh && !environment.screen && !environment.cmux);
        assert!(environment.herdr);
        assert_eq!(environment.term.as_deref(), Some("screen\u{fffd}[2J"));
    }

    #[test]
    fn cmux_draws_no_image_below_cell_backgrounds() {
        let mut capabilities = ghostty();
        assert!(capabilities.draws_below_cell_backgrounds());
        capabilities.environment.cmux = true;
        assert!(!capabilities.draws_below_cell_backgrounds());
        // kitty started in cmux has its variable too.
        capabilities.version = Some(TerminalVersion {
            name: "kitty".into(),
            version: Some("0.51.1".into()),
        });
        assert!(capabilities.draws_below_cell_backgrounds());
    }

    #[test]
    fn over_ssh_cmux_is_known_by_what_it_lacks() {
        let mut capabilities = ghostty();
        capabilities.environment.ssh = true;
        capabilities.graphics.updates = ImageUpdates::ALL;
        assert!(capabilities.draws_below_cell_backgrounds());
        assert!(!capabilities.replaces_images_atomically());
        capabilities.graphics.updates = ImageUpdates::default();
        assert!(!capabilities.draws_below_cell_backgrounds());
        assert!(capabilities.replaces_images_atomically());
        // Locally, cmux is identified by its environment variable instead.
        capabilities.environment.ssh = false;
        assert!(capabilities.draws_below_cell_backgrounds());
        // iTerm2 also lacks partial edits, but still draws images below cell backgrounds.
        capabilities.environment.ssh = true;
        capabilities.version = Some(TerminalVersion {
            name: "iTerm2".into(),
            version: Some("3.7.10".into()),
        });
        assert!(capabilities.draws_below_cell_backgrounds());
        assert!(!capabilities.replaces_images_atomically());
    }

    #[test]
    fn kitty_counts_as_old_until_it_answers_feature_queries() {
        let mut capabilities = ghostty();
        assert!(capabilities.accepts_transient_hint());
        assert!(!capabilities.edits_like_old_kitty());
        capabilities.version = Some(TerminalVersion {
            name: "kitty".into(),
            version: Some("0.45.0".into()),
        });
        assert!(!capabilities.accepts_transient_hint());
        assert!(capabilities.edits_like_old_kitty());
        capabilities.graphics.features = vec![FeatureReply {
            action: Action::TransmitAndDisplay,
            keys: vec![(b'N', "1".into())],
        }];
        assert!(capabilities.accepts_transient_hint());
        assert!(!capabilities.edits_like_old_kitty());
    }

    #[test]
    fn unidentified_terminals_get_no_transient_hint_unless_a_feature_query_confirms_it() {
        let mut capabilities = ghostty();
        capabilities.tmux = Some(Tmux {
            passthrough: true,
            outer: None,
        });
        assert!(!capabilities.accepts_transient_hint());
        capabilities.graphics.features = vec![FeatureReply {
            action: Action::TransmitAndDisplay,
            keys: vec![(b'N', "1".into())],
        }];
        assert!(capabilities.accepts_transient_hint());
    }

    #[test]
    fn applications_built_on_ghostty_go_by_their_variables() {
        let mut capabilities = ghostty();
        assert_eq!(capabilities.ghostty_app(), None);
        assert!(capabilities.drawn_by_ghostty());
        // Herdr's window draws pictures in its cells' colors.
        capabilities.environment.herdr = true;
        assert_eq!(capabilities.ghostty_app(), Some(GhosttyApp::Herdr));
        assert!(!capabilities.drawn_by_ghostty());
        // A terminal with both variables is one of a cmux started from Herdr's.
        capabilities.environment.cmux = true;
        assert_eq!(capabilities.ghostty_app(), Some(GhosttyApp::Cmux));
        assert!(capabilities.drawn_by_ghostty());
        // Inside tmux, the terminal outside goes by it.
        let outside = capabilities.version.replace(TerminalVersion {
            name: "tmux".into(),
            version: Some("3.8".into()),
        });
        capabilities.tmux = Some(Tmux {
            passthrough: true,
            outer: outside,
        });
        assert_eq!(capabilities.ghostty_app(), Some(GhosttyApp::Cmux));
        let report = capabilities.to_string();
        assert!(
            report.starts_with("Terminal          tmux 3.8, in cmux (ghostty 1.4.0)\n"),
            "{report}"
        );
        // Nothing names the terminal outside a tmux that passes nothing on.
        capabilities.tmux = Some(Tmux {
            passthrough: false,
            outer: None,
        });
        assert_eq!(capabilities.ghostty_app(), None);
        assert!(!capabilities.drawn_by_ghostty());
    }
}
