//! Shared session setup: translating global CLI options to `tgk::Options`, logging, and opening
//! the terminal app.

use std::fmt::Write as _;
use std::io::IsTerminal;
use std::path::PathBuf;

use tgk::log::Level;
use tgk::{App, ColorCorrection, ColorScheme, Keyboard, Options, Preference, Shortcuts, Transport};

use crate::Error;
use crate::cli::GlobalOptions;
use crate::cli::value::{self, LogLevel, Theme};

pub(crate) fn transport(global: &GlobalOptions) -> Option<Transport> {
    match global.transport {
        value::Transport::Auto => None,
        value::Transport::SharedMemory => Some(Transport::SharedMemory),
        value::Transport::TempFile => Some(Transport::TempFile),
        value::Transport::Inline => Some(Transport::Inline),
    }
}

pub(crate) fn color_correction(global: &GlobalOptions) -> ColorCorrection {
    match global.color_correction {
        value::ColorCorrection::Auto => ColorCorrection::Auto,
        value::ColorCorrection::Off => ColorCorrection::Off,
        value::ColorCorrection::DisplayP3 => ColorCorrection::DisplayP3,
    }
}

pub(crate) fn color_scheme(theme: Theme) -> Option<ColorScheme> {
    match theme {
        Theme::Dark => Some(ColorScheme::Dark),
        Theme::Light => Some(ColorScheme::Light),
        Theme::Auto => None,
    }
}

/// Formats the default runtime shortcut labels for a status bar (e.g. ` | F12 HUD | Ctrl+Q quit`).
pub(crate) fn runtime_keys(keyboard: Keyboard) -> String {
    let shortcuts = Shortcuts::default();
    let mut text = String::new();
    if let Some(hud) = shortcuts.hud {
        let _ = write!(text, " | {} HUD", hud.label(keyboard));
    }
    if let Some(quit) = shortcuts.quit.first() {
        let _ = write!(text, " | {} quit", quit.label(keyboard));
    }
    text
}

pub(crate) fn options(global: &GlobalOptions, trace: Option<PathBuf>) -> Options {
    let transport = transport(global);
    let dynamic_resolution = match global.dynamic_resolution {
        value::DynamicResolution::Auto => tgk::DynamicResolution::Auto,
        value::DynamicResolution::On => tgk::DynamicResolution::On,
        value::DynamicResolution::Off => tgk::DynamicResolution::Off,
    };
    let prefer = match global.prefer {
        value::Preference::Smoothness => Preference::Smoothness,
        value::Preference::Sharpness => Preference::Sharpness,
    };
    let mut options = Options::default()
        .transport(transport)
        .dynamic_resolution(dynamic_resolution)
        .color_correction(color_correction(global))
        .prefer(prefer)
        .device_pixel_ratio(global.scale.map(value::DevicePixelRatio::get))
        .color_scheme(color_scheme(global.theme))
        .mouse(global.mouse)
        .trace(trace);
    if let Some(fps) = global.max_fps {
        options = options.max_fps(f64::from(fps.get()));
    }
    if let Some(scale) = global.min_scale {
        options = options.min_scale(f64::from(scale.get()));
    }
    options
}

pub(crate) fn start_log(global: &GlobalOptions) -> Result<(), Error> {
    let Some(path) = &global.log_file else {
        return Ok(());
    };
    let level = match global.log_level {
        Some(LogLevel::Error) => Level::Error,
        Some(LogLevel::Warn) | None => Level::Warn,
        Some(LogLevel::Info) => Level::Info,
        Some(LogLevel::Debug) => Level::Debug,
        Some(LogLevel::Trace) => Level::Trace,
    };
    tgk::log::init(path, level).map_err(|source| Error::Log {
        path: path.clone(),
        source,
    })
}

/// Logs a warning and shows it as an in-app notice instead of writing to stderr (which may share
/// the terminal being drawn to).
pub(crate) fn warn(app: &mut App, what: &str) {
    tgk::log::write(Level::Warn, module_path!(), format_args!("{what}"));
    let mut notice = what.to_owned();
    if let Some(first) = notice.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    app.notice(&notice);
}

/// Fails fast if stdout is redirected to a file or pipe.
pub(crate) fn require_terminal() -> Result<(), Error> {
    if std::io::stdout().is_terminal() {
        Ok(())
    } else {
        Err(Error::NotTheTerminal)
    }
}

pub(crate) fn open(options: Options) -> Result<App, Error> {
    // Reject files/pipes before probing; `stdout_is_terminal` catches mismatched ttys afterward.
    require_terminal()?;
    let app = App::open(options).map_err(Error::App)?;
    if !app.stdout_is_terminal() {
        return Err(Error::NotTheTerminal);
    }
    Ok(app)
}
