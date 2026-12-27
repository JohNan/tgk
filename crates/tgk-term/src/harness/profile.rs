//! Scripted terminal profiles used by [`Harness`](super::Harness).

use tgk_core::{CellSize, ColorScheme, Rgba8};
use tgk_protocol::sequence::{DecMode, KeyboardFlags};

use crate::capabilities::ImageUpdates;

/// Behavior profile for the scripted test terminal (identity, graphics, modes, keyboard, sizes,
/// and colors).
///
/// Built-in constructors replicate real terminals (`ghostty`, `kitty`, `iterm2`, `cmux`, `tmux`,
/// and a plain no-graphics terminal). Fields are public so tests can tweak individual capabilities.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Profile {
    /// `XTVERSION` reply text (e.g., `"ghostty 1.4.0"`), or `None` to ignore `XTVERSION`.
    pub version: Option<&'static str>,
    /// `DA1` parameters between `CSI` and `c` (e.g., `"?62;22;52"`).
    pub device_attributes: &'static str,
    /// Terminal Graphics Protocol settings, or `None` if unsupported.
    pub graphics: Option<GraphicsProfile>,
    /// DEC private modes reported as recognized in `DECRQM` replies.
    pub modes: &'static [DecMode],
    /// Supported Kitty keyboard protocol flags, or `None` if unsupported.
    pub keyboard: Option<KeyboardFlags>,
    /// Cell size in device pixels, if known. Used for window dimensions, and for `CSI 14 t` and
    /// `CSI 16 t` replies unless [`Profile::reports_points`] is set.
    pub cell_size: Option<CellSize>,
    /// Whether the terminal reports sizes in points on a 2× display (like iTerm2 3.7): `CSI 14 t`
    /// and `CSI 16 t` reply at half the pixel size, and `OSC 1337 ; ReportCellSize` reports a
    /// scale of 2.
    pub reports_points: bool,
    /// Default foreground color (`OSC 10`), if reported.
    pub foreground: Option<Rgba8>,
    /// Default background color (`OSC 11`), if reported.
    pub background: Option<Rgba8>,
    /// Color scheme reported for `CSI ? 996 n`, if any.
    pub color_scheme: Option<ColorScheme>,
    /// Whether `DECXCPR` (`CSI ? 6 n`) is answered (plain `CSI 6 n` is always answered).
    pub extended_cursor_reports: bool,
    /// Outer terminal profile for tmux when `allow-passthrough` is enabled.
    pub passthrough: Option<Box<Profile>>,
    /// Environment variables exposed to programs running under this profile.
    pub environment: Vec<(&'static str, &'static str)>,
}

/// Terminal Graphics Protocol configuration for a [`Profile`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct GraphicsProfile {
    /// Local transport availability (inline transport is always enabled).
    pub transports: Transports,
    /// Supported image formats and in-place update commands. Unsupported updates are refused with
    /// an error when `feature_queries` is `true`, and silently ignored otherwise.
    pub updates: ImageUpdates,
    /// Whether feature queries (`a=q,e=…`) are supported.
    pub feature_queries: bool,
    /// Formatting style for graphics error replies.
    pub errors: ErrorStyle,
}

/// Which local pixel transports are reachable by the scripted terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Transports {
    /// POSIX shared-memory objects (`t=s`).
    pub shared_memory: bool,
    /// Auto-deleted temporary files (`t=t`).
    pub temp_file: bool,
    /// Regular files (`t=f`).
    pub file: bool,
}

impl Transports {
    /// All local transports enabled (same-machine terminal).
    pub const LOCAL: Self = Self {
        shared_memory: true,
        temp_file: true,
        file: true,
    };

    /// No local transports enabled (remote/SSH terminal).
    pub const REMOTE: Self = Self {
        shared_memory: false,
        temp_file: false,
        file: false,
    };
}

impl GraphicsProfile {
    /// Creates a local graphics profile with all transports and image updates enabled.
    #[must_use]
    pub const fn local(errors: ErrorStyle, feature_queries: bool) -> Self {
        Self {
            transports: Transports::LOCAL,
            updates: ImageUpdates::ALL,
            feature_queries,
            errors,
        }
    }

    /// Returns a copy of this profile with PNG support enabled and all in-place image updates
    /// disabled.
    #[must_use]
    pub const fn without_updates(self) -> Self {
        Self {
            updates: ImageUpdates {
                png: true,
                edits: false,
                png_edits: false,
                copies: false,
            },
            ..self
        }
    }

    /// Returns a copy of this profile configured for a remote session (inline transport only).
    #[must_use]
    pub const fn remote(self) -> Self {
        Self {
            transports: Transports::REMOTE,
            ..self
        }
    }
}

/// Formatting style for Terminal Graphics Protocol error replies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorStyle {
    /// Ghostty style (`EINVAL: message`, with a space after the colon).
    Ghostty,
    /// kitty style (`EINVAL:message`, no space after the colon).
    Kitty,
}

const MODES_BASIC: &[DecMode] = &[
    DecMode::MOUSE_PRESSES,
    DecMode::MOUSE_DRAGS,
    DecMode::MOUSE_MOTION,
    DecMode::FOCUS_REPORTS,
    DecMode::MOUSE_SGR,
    DecMode::ALTERNATE_SCREEN,
    DecMode::BRACKETED_PASTE,
];

const MODES_TMUX: &[DecMode] = &[
    DecMode::MOUSE_PRESSES,
    DecMode::MOUSE_DRAGS,
    DecMode::MOUSE_MOTION,
    DecMode::FOCUS_REPORTS,
    DecMode::MOUSE_SGR,
    DecMode::ALTERNATE_SCREEN,
    DecMode::BRACKETED_PASTE,
    DecMode::SYNCHRONIZED_OUTPUT,
    DecMode::COLOR_SCHEME_REPORTS,
];

const MODES_CMUX: &[DecMode] = &[
    DecMode::MOUSE_PRESSES,
    DecMode::MOUSE_DRAGS,
    DecMode::MOUSE_MOTION,
    DecMode::FOCUS_REPORTS,
    DecMode::MOUSE_SGR,
    DecMode::ALTERNATE_SCREEN,
    DecMode::BRACKETED_PASTE,
    DecMode::SYNCHRONIZED_OUTPUT,
    DecMode::MOUSE_SGR_PIXELS,
    DecMode::COLOR_SCHEME_REPORTS,
    DecMode::IN_BAND_RESIZE,
];

const MODES_GHOSTTY_KITTY: &[DecMode] = &[
    DecMode::MOUSE_PRESSES,
    DecMode::MOUSE_DRAGS,
    DecMode::MOUSE_MOTION,
    DecMode::FOCUS_REPORTS,
    DecMode::MOUSE_SGR,
    DecMode::ALTERNATE_SCREEN,
    DecMode::BRACKETED_PASTE,
    DecMode::SYNCHRONIZED_OUTPUT,
    DecMode::MOUSE_SGR_PIXELS,
    DecMode::COLOR_SCHEME_REPORTS,
    DecMode::IN_BAND_RESIZE,
    DecMode::VISIBILITY_REPORTS,
];

impl Profile {
    /// Ghostty 1.4.0 on a Retina display (all local transports, no feature queries, all keyboard
    /// flags, 16×34 px cells, light OS appearance over a dark background).
    #[must_use]
    pub fn ghostty() -> Self {
        Self {
            version: Some("ghostty 1.4.0"),
            device_attributes: "?62;22;52",
            graphics: Some(GraphicsProfile::local(ErrorStyle::Ghostty, false)),
            modes: MODES_GHOSTTY_KITTY,
            keyboard: Some(KeyboardFlags::ALL),
            cell_size: Some(CellSize::new(16, 34)),
            reports_points: false,
            foreground: Some(Rgba8::opaque(0xff, 0xff, 0xff)),
            background: Some(Rgba8::opaque(0x28, 0x2c, 0x34)),
            color_scheme: Some(ColorScheme::Light),
            extended_cursor_reports: true,
            passthrough: None,
            environment: vec![
                ("TERM", "xterm-ghostty"),
                ("TERM_PROGRAM", "ghostty"),
                ("TERM_PROGRAM_VERSION", "1.4.0"),
                ("COLORTERM", "truecolor"),
            ],
        }
    }

    /// Ghostty 1.3.1 (same as Ghostty 1.4.0, but without `DECXCPR` or in-place image updates).
    #[must_use]
    pub fn ghostty_1_3() -> Self {
        let ghostty = Self::ghostty();
        Self {
            version: Some("ghostty 1.3.1"),
            graphics: ghostty.graphics.map(GraphicsProfile::without_updates),
            extended_cursor_reports: false,
            ..ghostty
        }
    }

    /// kitty 0.51.1 (all local transports, feature queries, all keyboard flags, visibility
    /// reports, and kitty's trailing-semicolon `DA1` reply).
    #[must_use]
    pub fn kitty() -> Self {
        Self {
            version: Some("kitty(0.51.1)"),
            device_attributes: "?62;52;",
            graphics: Some(GraphicsProfile::local(ErrorStyle::Kitty, true)),
            modes: MODES_GHOSTTY_KITTY,
            keyboard: Some(KeyboardFlags::ALL),
            cell_size: Some(CellSize::new(18, 36)),
            reports_points: false,
            foreground: Some(Rgba8::opaque(0xdd, 0xdd, 0xdd)),
            background: Some(Rgba8::opaque(0x00, 0x00, 0x00)),
            color_scheme: Some(ColorScheme::Dark),
            extended_cursor_reports: true,
            passthrough: None,
            environment: vec![("TERM", "xterm-kitty"), ("COLORTERM", "truecolor")],
        }
    }

    /// kitty 0.45.0 (same as kitty 0.51.1, but without feature queries).
    #[must_use]
    pub fn kitty_0_45() -> Self {
        Self {
            version: Some("kitty(0.45.0)"),
            graphics: Some(GraphicsProfile::local(ErrorStyle::Kitty, false)),
            ..Self::kitty()
        }
    }

    /// iTerm2 3.7.10 on a Retina display (all local transports, feature queries, no image updates,
    /// all keyboard flags, 14×34 px cells reported as 7×17 pt by `CSI 16 t`, light colors).
    #[must_use]
    pub fn iterm2() -> Self {
        Self {
            version: Some("iTerm2 3.7.10"),
            device_attributes: "?64;1;2;4;6;17;18;21;22;52",
            graphics: Some(GraphicsProfile::local(ErrorStyle::Kitty, true).without_updates()),
            modes: MODES_GHOSTTY_KITTY,
            keyboard: Some(KeyboardFlags::ALL),
            cell_size: Some(CellSize::new(14, 34)),
            reports_points: true,
            foreground: Some(Rgba8::opaque(0x10, 0x10, 0x10)),
            background: Some(Rgba8::opaque(0xfa, 0xfa, 0xfa)),
            color_scheme: Some(ColorScheme::Light),
            extended_cursor_reports: true,
            passthrough: None,
            environment: vec![
                ("TERM", "xterm-256color"),
                ("TERM_PROGRAM", "iTerm.app"),
                ("TERM_PROGRAM_VERSION", "3.7.10"),
                ("LC_TERMINAL", "iTerm2"),
                ("LC_TERMINAL_VERSION", "3.7.10"),
                ("COLORTERM", "truecolor"),
            ],
        }
    }

    /// cmux 0.65.2 (Ghostty 1.3 fork with `CMUX_SURFACE_ID`, light colors, and no visibility reports).
    #[must_use]
    pub fn cmux() -> Self {
        Self {
            version: Some("ghostty 1.3.2-HEAD-+cb1ef70"),
            modes: MODES_CMUX,
            foreground: Some(Rgba8::opaque(0x00, 0x00, 0x00)),
            background: Some(Rgba8::opaque(0xfe, 0xff, 0xff)),
            environment: vec![
                ("TERM", "xterm-256color"),
                ("TERM_PROGRAM", "ghostty"),
                ("TERM_PROGRAM_VERSION", "1.3.2-HEAD-+cb1ef70"),
                ("COLORTERM", "truecolor"),
                ("CMUX_SURFACE_ID", "CA3D6953-2AAE-4290-BDEC-92515B9B1A97"),
            ],
            ..Self::ghostty_1_3()
        }
    }

    /// Basic terminal without graphics or the Kitty keyboard protocol (like a minimal xterm).
    #[must_use]
    pub fn no_graphics() -> Self {
        Self {
            version: None,
            device_attributes: "?1;2",
            graphics: None,
            modes: MODES_BASIC,
            keyboard: None,
            cell_size: None,
            reports_points: false,
            foreground: None,
            background: None,
            color_scheme: None,
            extended_cursor_reports: true,
            passthrough: None,
            environment: vec![("TERM", "xterm-256color")],
        }
    }

    /// tmux 3.8 with default `allow-passthrough off` (swallows graphics and passthrough sequences).
    #[must_use]
    pub fn tmux() -> Self {
        Self {
            version: Some("tmux 3.8"),
            device_attributes: "?1;2;4",
            graphics: None,
            modes: MODES_TMUX,
            keyboard: None,
            cell_size: Some(CellSize::new(16, 34)),
            reports_points: false,
            foreground: Some(Rgba8::opaque(0xff, 0xff, 0xff)),
            background: Some(Rgba8::opaque(0x28, 0x2c, 0x34)),
            color_scheme: Some(ColorScheme::Light),
            extended_cursor_reports: false,
            passthrough: None,
            environment: vec![
                ("TERM", "tmux-256color"),
                ("TERM_PROGRAM", "tmux"),
                ("TERM_PROGRAM_VERSION", "3.8"),
                ("TMUX", "/private/tmp/tmux-501/default,4242,0"),
            ],
        }
    }

    /// Enables tmux `allow-passthrough` forwarding wrapped sequences to `outer`.
    #[must_use]
    pub fn passing_through_to(mut self, outer: Self) -> Self {
        self.passthrough = Some(Box::new(outer));
        self
    }

    /// Simulates running this terminal over SSH (disables local transports and sets `SSH_CONNECTION`).
    #[must_use]
    pub fn over_ssh(mut self) -> Self {
        self.graphics = self.graphics.map(GraphicsProfile::remote);
        self.passthrough = self.passthrough.map(|outer| Box::new(outer.over_ssh()));
        self.environment.retain(|&(name, _)| name == "TERM");
        self.environment
            .push(("SSH_CONNECTION", "10.0.0.2 52100 10.0.0.3 22"));
        self
    }

    /// Returns `true` if this profile recognizes `mode`.
    #[must_use]
    pub fn recognizes(&self, mode: DecMode) -> bool {
        self.modes.contains(&mode)
    }
}
