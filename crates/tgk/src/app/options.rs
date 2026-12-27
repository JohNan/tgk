//! Configuration options for [`App`](super::App): transports, frame pacing, dynamic
//! resolution, color correction, and keyboard shortcuts.

use std::fmt::{self, Write as _};
use std::path::PathBuf;
use std::time::Duration;

use tgk_core::ColorScheme;
use tgk_core::kernel::DisplayP3;
use tgk_term::{Capabilities, Key, KeyEvent, KeyKind, Modifiers};

use crate::presenter::{
    DEFAULT_MAX_FPS, DEFAULT_MIN_SCALE, DEFAULT_TILE_SIZE, DEFAULT_TILING_THRESHOLD, MAX_IN_FLIGHT,
    Preference,
};
use crate::transport::Transport;

/// Controls whether frames may be temporarily downscaled during heavy motion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum DynamicResolution {
    /// Enabled for live surfaces; disabled for still surfaces.
    #[default]
    Auto,
    /// Enabled for all surfaces.
    On,
    /// Disabled for all surfaces.
    Off,
}

impl fmt::Display for DynamicResolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        })
    }
}

/// Controls color-space conversion for terminals that interpret image pixels differently from
/// text cell colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum ColorCorrection {
    /// Automatically converts sRGB pixels to Display P3 when running locally inside Ghostty on
    /// macOS (where Ghostty interprets images as Display P3 while converting cell colors
    /// from sRGB). Disabled for all other terminals, including Herdr and remote sessions.
    #[default]
    Auto,
    /// Sends sRGB pixels unmodified, per the Terminal Graphics Protocol specification.
    Off,
    /// Always converts sRGB pixels to Display P3.
    DisplayP3,
}

impl ColorCorrection {
    /// Resolves `Auto` into a concrete mode using probed terminal `capabilities`.
    ///
    /// Returns [`ColorCorrection::DisplayP3`] only for local Ghostty sessions on macOS;
    /// otherwise returns [`ColorCorrection::Off`].
    #[must_use]
    pub fn resolve(self, capabilities: &Capabilities) -> Self {
        self.resolve_for(
            capabilities.drawn_by_ghostty(),
            capabilities.graphics.is_local(),
        )
    }

    /// Resolves `Auto` from explicit `ghostty` and `local` flags (for processes that detect the
    /// terminal from environment variables without probing).
    #[must_use]
    pub fn resolve_for(self, ghostty: bool, local: bool) -> Self {
        match self {
            Self::Auto if ghostty && local && cfg!(target_os = "macos") => Self::DisplayP3,
            Self::Auto => Self::Off,
            chosen => chosen,
        }
    }

    /// Returns the [`DisplayP3`] converter if this mode is [`ColorCorrection::DisplayP3`].
    ///
    /// Returns `None` for `Off` and unresolved `Auto`.
    #[must_use]
    pub fn conversion(self) -> Option<&'static DisplayP3> {
        (self == Self::DisplayP3).then(DisplayP3::get)
    }
}

impl fmt::Display for ColorCorrection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::Off => "off",
            Self::DisplayP3 => "Display P3",
        })
    }
}

/// A keyboard shortcut combining a [`Key`] and [`Modifiers`] (for example, `Ctrl+Q`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyChord {
    /// Primary key.
    pub key: Key,
    /// Required modifiers (Caps Lock and Num Lock are ignored during matching).
    pub modifiers: Modifiers,
}

impl KeyChord {
    /// Creates a shortcut from `key` and `modifiers`.
    #[must_use]
    pub const fn new(key: Key, modifiers: Modifiers) -> Self {
        Self { key, modifiers }
    }

    /// Returns `true` if `event` is a key press matching this chord (ignoring lock keys,
    /// repeats, and releases).
    #[must_use]
    pub fn matches(&self, event: &KeyEvent) -> bool {
        event.kind == KeyKind::Press
            && event.key == self.key
            && event.modifiers.without_locks() == self.modifiers
    }

    /// Formats the shortcut in platform-native notation: e.g. `⌘L`, `⌃Q`, `⇧⌘=` on macOS or
    /// `Ctrl+L`, `Ctrl+Q`, `Alt+←` on PC keyboards. Lock keys are omitted.
    #[must_use]
    pub fn label(&self, keyboard: Keyboard) -> String {
        let modifiers = self.modifiers.without_locks();
        let mut label = String::new();
        match keyboard {
            // macOS menus order modifier symbols as ⌃ ⌥ ⇧ ⌘; prefix non-Mac modifiers if present.
            Keyboard::Mac => {
                for (modifier, symbol) in [
                    (Modifiers::HYPER, "Hyper+"),
                    (Modifiers::META, "Meta+"),
                    (Modifiers::CTRL, "⌃"),
                    (Modifiers::ALT, "⌥"),
                    (Modifiers::SHIFT, "⇧"),
                    (Modifiers::SUPER, "⌘"),
                ] {
                    if modifiers.contains(modifier) {
                        label.push_str(symbol);
                    }
                }
            }
            Keyboard::Pc if modifiers.is_empty() => {}
            Keyboard::Pc => {
                let _ = write!(label, "{modifiers}+");
            }
        }
        label.push_str(&key_label(self.key, keyboard));
        label
    }
}

fn key_label(key: Key, keyboard: Keyboard) -> String {
    let symbol = match (key, keyboard) {
        (Key::Char(' '), _) => "Space",
        (Key::Char(c), _) => return c.to_uppercase().collect(),
        (Key::Left, _) => "←",
        (Key::Right, _) => "→",
        (Key::Up, _) => "↑",
        (Key::Down, _) => "↓",
        (Key::Enter, Keyboard::Mac) => "↩",
        (Key::Tab, Keyboard::Mac) => "⇥",
        (Key::Escape, Keyboard::Mac) => "⎋",
        (Key::Backspace, Keyboard::Mac) => "⌫",
        (Key::Delete, Keyboard::Mac) => "⌦",
        (Key::Home, Keyboard::Mac) => "↖",
        (Key::End, Keyboard::Mac) => "↘",
        (Key::PageUp, Keyboard::Mac) => "⇞",
        (Key::PageDown, Keyboard::Mac) => "⇟",
        (key, _) => return key.to_string(),
    };
    symbol.to_owned()
}

impl fmt::Display for KeyChord {
    /// Formats using PC notation (e.g. `Ctrl+Q` or `F12`). Use [`KeyChord::label`] for
    /// platform-specific formatting.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label(Keyboard::Pc))
    }
}

/// Keyboard convention used for formatting shortcut labels and picking platform modifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Keyboard {
    /// macOS keyboard (`⌘`, `⌥`, `⌃`).
    Mac,
    /// Standard PC keyboard (`Ctrl`, `Alt`, `Super`).
    Pc,
}

impl Keyboard {
    /// Returns [`Keyboard::Mac`] on macOS and [`Keyboard::Pc`] on all other platforms.
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Mac
        } else {
            Self::Pc
        }
    }
}

/// Global keyboard shortcuts intercepted by [`App`](super::App) before reaching focused content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortcuts {
    /// Chords that exit the session with [`Exit::Quit`](super::Exit::Quit).
    pub quit: Vec<KeyChord>,
    /// Copies the focused surface's text selection to the clipboard, or quits if nothing is
    /// selected or no surface is focused.
    pub copy: Option<KeyChord>,
    /// Toggles the performance HUD overlay.
    pub hud: Option<KeyChord>,
    /// Suspends the process and restores the shell (like `Ctrl+Z` in job-control shells).
    pub suspend: Option<KeyChord>,
    /// Application-defined chords forwarded to [`App::next`](super::App::next) as
    /// [`Event::Key`](super::Event::Key) even while an interactive surface has focus.
    pub application: Vec<KeyChord>,
    /// Chords that immediately focus the toolbar's address bar (when a toolbar is present),
    /// ensuring subsequent keystrokes land in the address bar without racing the event loop.
    pub address: Vec<KeyChord>,
}

impl Default for Shortcuts {
    /// Defaults: `Ctrl+Q` quits, `Ctrl+C` copies or quits, `F12` toggles the HUD, `Ctrl+Z`
    /// suspends; no custom application or address-bar shortcuts.
    fn default() -> Self {
        Self {
            quit: vec![KeyChord::new(Key::Char('q'), Modifiers::CTRL)],
            copy: Some(KeyChord::new(Key::Char('c'), Modifiers::CTRL)),
            hud: Some(KeyChord::new(Key::F(12), Modifiers::NONE)),
            suspend: Some(KeyChord::new(Key::Char('z'), Modifiers::CTRL)),
            application: Vec::new(),
            address: Vec::new(),
        }
    }
}

impl Shortcuts {
    /// Disables all built-in runtime shortcuts.
    #[must_use]
    pub fn none() -> Self {
        Self {
            quit: Vec::new(),
            copy: None,
            hud: None,
            suspend: None,
            application: Vec::new(),
            address: Vec::new(),
        }
    }

    /// Appends `chords` to [`Shortcuts::address`].
    #[must_use]
    pub fn with_address(mut self, chords: impl IntoIterator<Item = KeyChord>) -> Self {
        self.address.extend(chords);
        self
    }

    /// Appends `chords` to [`Shortcuts::application`].
    #[must_use]
    pub fn with_application(mut self, chords: impl IntoIterator<Item = KeyChord>) -> Self {
        self.application.extend(chords);
        self
    }
}

/// Configuration for [`App::open`](super::App::open).
///
/// Start with [`Options::default`] and customize with builder methods. Out-of-range numeric
/// values are clamped automatically.
#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    pub(crate) terminal: tgk_term::Options,
    pub(crate) transport: Option<Transport>,
    pub(crate) max_fps: f64,
    pub(crate) dynamic_resolution: DynamicResolution,
    pub(crate) min_scale: f64,
    pub(crate) prefer: Preference,
    pub(crate) tile_size: u32,
    pub(crate) tiling_threshold: f64,
    pub(crate) credits: Option<usize>,
    pub(crate) device_pixel_ratio: Option<f32>,
    pub(crate) color_scheme: Option<ColorScheme>,
    pub(crate) shortcuts: Shortcuts,
    pub(crate) mouse: bool,
    pub(crate) flush_timeout: Duration,
    pub(crate) trace: Option<PathBuf>,
    pub(crate) color_correction: ColorCorrection,
    pub(crate) placeholders: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            terminal: tgk_term::Options::default(),
            transport: None,
            max_fps: DEFAULT_MAX_FPS,
            dynamic_resolution: DynamicResolution::Auto,
            min_scale: DEFAULT_MIN_SCALE,
            prefer: Preference::Smoothness,
            tile_size: DEFAULT_TILE_SIZE,
            tiling_threshold: DEFAULT_TILING_THRESHOLD,
            credits: None,
            device_pixel_ratio: None,
            color_scheme: None,
            shortcuts: Shortcuts::default(),
            mouse: true,
            flush_timeout: Duration::from_secs(2),
            trace: None,
            color_correction: ColorCorrection::Auto,
            placeholders: false,
        }
    }
}

impl Options {
    /// Sets low-level terminal opening and capability-probing options.
    #[must_use]
    pub fn terminal(mut self, options: tgk_term::Options) -> Self {
        self.terminal = options;
        self
    }

    /// Forces a specific pixel [`Transport`], or `None` (default) to auto-select the fastest
    /// supported transport (`SharedMemory`, then `TempFile`, then `Inline`).
    #[must_use]
    pub fn transport(mut self, transport: Option<Transport>) -> Self {
        self.transport = transport;
        self
    }

    /// Caps presentation rate in frames per second (clamped to `1.0..=1000.0`, default `60.0`).
    #[must_use]
    pub fn max_fps(mut self, fps: f64) -> Self {
        self.max_fps = if fps.is_nan() {
            DEFAULT_MAX_FPS
        } else {
            fps.clamp(1.0, 1000.0)
        };
        self
    }

    /// Controls dynamic resolution scaling during heavy motion (default [`DynamicResolution::Auto`]).
    #[must_use]
    pub fn dynamic_resolution(mut self, mode: DynamicResolution) -> Self {
        self.dynamic_resolution = mode;
        self
    }

    /// Sets the lowest allowed scale factor for dynamic resolution (clamped to `0.01..=1.0`,
    /// default `0.35`).
    ///
    /// When pixels are sent inline (such as over SSH), resolution is only ever reduced to 1/2,
    /// 1/3, or 1/4; the default (`0.35`) allows 1/2 and 1/3.
    #[must_use]
    pub fn min_scale(mut self, scale: f64) -> Self {
        self.min_scale = if scale.is_nan() {
            DEFAULT_MIN_SCALE
        } else {
            scale.clamp(0.01, 1.0)
        };
        self
    }

    /// Sets whether dynamic resolution favors smoothness or sharpness (default [`Preference::Smoothness`]).
    #[must_use]
    pub fn prefer(mut self, preference: Preference) -> Self {
        self.prefer = preference;
        self
    }

    /// Sets the target tile edge length in device pixels, rounded to whole cells (default `256`).
    #[must_use]
    pub fn tile_size(mut self, pixels: u32) -> Self {
        self.tile_size = pixels.max(1);
        self
    }

    /// Sets the maximum fraction of dirty tiles (`0.0..=1.0`, default `0.4`) for tiled updates.
    #[must_use]
    pub fn tiling_threshold(mut self, share: f64) -> Self {
        self.tiling_threshold = if share.is_nan() {
            DEFAULT_TILING_THRESHOLD
        } else {
            share.clamp(0.0, 1.0)
        };
        self
    }

    /// Sets a fixed limit on frames in flight per surface (clamped to `1..=32`).
    ///
    /// When `None` (the default), the limit adapts automatically: 1 or 2 locally, and enough to
    /// cover the round trip over a link such as SSH.
    #[must_use]
    pub fn credits(mut self, credits: Option<usize>) -> Self {
        self.credits = credits.map(|credits| credits.clamp(1, MAX_IN_FLIGHT));
        self
    }

    /// Overrides the device pixel ratio for web content, or `None` (default) to estimate from
    /// terminal cell height.
    #[must_use]
    pub fn device_pixel_ratio(mut self, ratio: Option<f32>) -> Self {
        self.device_pixel_ratio = ratio.filter(|ratio| ratio.is_finite() && *ratio > 0.0);
        self
    }

    /// Overrides the preferred [`ColorScheme`], or `None` (default) to match the terminal.
    #[must_use]
    pub fn color_scheme(mut self, scheme: Option<ColorScheme>) -> Self {
        self.color_scheme = scheme;
        self
    }

    /// Configures global runtime [`Shortcuts`].
    #[must_use]
    pub fn shortcuts(mut self, shortcuts: Shortcuts) -> Self {
        self.shortcuts = shortcuts;
        self
    }

    /// Enables or disables mouse capture for interactive surfaces (default `true`).
    ///
    /// When `false`, the terminal keeps normal mouse selection and surfaces receive keyboard
    /// input only.
    #[must_use]
    pub fn mouse(mut self, mouse: bool) -> Self {
        self.mouse = mouse;
        self
    }

    /// Writes a Chrome Trace Event JSON file (viewable in Perfetto) to `path`, or disables
    /// tracing when `None` (default).
    #[must_use]
    pub fn trace(mut self, path: Option<PathBuf>) -> Self {
        self.trace = path;
        self
    }

    /// Maximum time [`App::close`](super::App::close) waits for in-flight frame fences before
    /// exiting (default 2 seconds).
    #[must_use]
    pub fn flush_timeout(mut self, timeout: Duration) -> Self {
        self.flush_timeout = timeout;
        self
    }

    /// Controls color-space conversion for terminals (default [`ColorCorrection::Auto`]).
    #[must_use]
    pub fn color_correction(mut self, correction: ColorCorrection) -> Self {
        self.color_correction = correction;
        self
    }

    /// Renders surfaces and images through Unicode placeholder cells rather than direct cursor
    /// placements (default `false`).
    ///
    /// Placeholder text is always enabled automatically inside tmux and for background-layer
    /// surfaces in cmux.
    #[must_use]
    pub fn placeholders(mut self, placeholders: bool) -> Self {
        self.placeholders = placeholders;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chords_match_presses_ignoring_lock_keys() {
        let quit = KeyChord::new(Key::Char('q'), Modifiers::CTRL);
        let press = KeyEvent::press(Key::Char('q'), Modifiers::CTRL | Modifiers::CAPS_LOCK);
        assert!(quit.matches(&press));
        let release = KeyEvent {
            kind: KeyKind::Release,
            ..press.clone()
        };
        assert!(!quit.matches(&release));
        assert!(!quit.matches(&KeyEvent::press(Key::Char('q'), Modifiers::NONE)));
        assert!(!quit.matches(&KeyEvent::press(
            Key::Char('q'),
            Modifiers::CTRL | Modifiers::SHIFT
        )));
        assert_eq!(quit.to_string(), "Ctrl+Q");
        assert_eq!(
            KeyChord::new(Key::F(12), Modifiers::NONE).to_string(),
            "F12"
        );
    }

    #[test]
    fn chords_are_written_as_each_keyboard_writes_them() {
        let shift = Modifiers::SHIFT;
        let chords = [
            (Key::Char('q'), Modifiers::CTRL, "⌃Q", "Ctrl+Q"),
            (Key::Char('l'), Modifiers::SUPER, "⌘L", "Super+L"),
            (
                Key::Char('='),
                Modifiers::SUPER | shift,
                "⇧⌘=",
                "Shift+Super+=",
            ),
            (Key::Left, Modifiers::ALT, "⌥←", "Alt+←"),
            (
                Key::Char('t'),
                Modifiers::ALT | Modifiers::CTRL,
                "⌃⌥T",
                "Ctrl+Alt+T",
            ),
            (Key::Backspace, Modifiers::SUPER, "⌘⌫", "Super+Backspace"),
            (Key::Enter, Modifiers::HYPER, "Hyper+↩", "Hyper+Enter"),
            (Key::Char(' '), Modifiers::NONE, "Space", "Space"),
            (Key::F(12), Modifiers::NONE, "F12", "F12"),
            // Lock keys are not part of a shortcut.
            (
                Key::Char('q'),
                Modifiers::CTRL | Modifiers::CAPS_LOCK,
                "⌃Q",
                "Ctrl+Q",
            ),
        ];
        for (key, modifiers, mac, pc) in chords {
            let chord = KeyChord::new(key, modifiers);
            assert_eq!(chord.label(Keyboard::Mac), mac);
            assert_eq!(chord.label(Keyboard::Pc), pc);
            assert_eq!(chord.to_string(), pc);
        }
        let current = if cfg!(target_os = "macos") {
            Keyboard::Mac
        } else {
            Keyboard::Pc
        };
        assert_eq!(Keyboard::current(), current);
    }

    #[test]
    fn defaults_and_clamping() {
        let options = Options::default()
            .max_fps(0.0)
            .min_scale(2.0)
            .tiling_threshold(f64::NAN)
            .credits(Some(0))
            .tile_size(0)
            .device_pixel_ratio(Some(-1.0));
        assert!((options.max_fps - 1.0).abs() < f64::EPSILON);
        assert!((options.min_scale - 1.0).abs() < f64::EPSILON);
        assert!((options.tiling_threshold - 0.4).abs() < f64::EPSILON);
        assert_eq!(options.credits, Some(1));
        let unlimited = Options::default().credits(Some(usize::MAX));
        assert_eq!(unlimited.credits, Some(32));
        assert_eq!(options.tile_size, 1);
        assert_eq!(options.device_pixel_ratio, None);
        let shortcuts = Shortcuts::default();
        assert_eq!(shortcuts.quit.len(), 1);
        assert_eq!(
            shortcuts.copy.map(|chord| chord.to_string()).as_deref(),
            Some("Ctrl+C")
        );
        assert_eq!(shortcuts.application, []);
        assert_eq!(Shortcuts::none().hud, None);
        let reload = KeyChord::new(Key::F(5), Modifiers::NONE);
        assert_eq!(
            Shortcuts::none().with_application([reload]).application,
            [reload]
        );
        assert!(options.mouse && !options.mouse(false).mouse);
        assert_eq!(DynamicResolution::Auto.to_string(), "auto");
    }
}
