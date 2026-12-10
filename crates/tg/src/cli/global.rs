//! Global CLI options and their `TGK_*` environment variable fallbacks.
//!
//! Precedence is CLI flags > non-empty environment variables > defaults. Environment lookups are
//! injected as a closure so the precedence rules can be tested without mutating process state.

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use bpaf::{Parser, construct, long, short};

use super::value::{
    ColorCorrection, DevicePixelRatio, DynamicResolution, LogLevel, MaxFps, MinScale, Preference,
    Theme, Transport,
};
use super::{FILE, argument};

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct GlobalArgs {
    pub(crate) transport: Option<Transport>,
    pub(crate) max_fps: Option<MaxFps>,
    pub(crate) dynamic_resolution: Option<DynamicResolution>,
    pub(crate) min_scale: Option<MinScale>,
    pub(crate) prefer: Option<Preference>,
    pub(crate) scale: Option<DevicePixelRatio>,
    pub(crate) theme: Option<Theme>,
    pub(crate) color_correction: Option<ColorCorrection>,
    pub(crate) no_mouse: bool,
    pub(crate) log_file: Option<PathBuf>,
    pub(crate) verbosity: usize,
}

/// Resolved global options (`None` defers to library defaults).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GlobalOptions {
    pub(crate) transport: Transport,
    pub(crate) max_fps: Option<MaxFps>,
    pub(crate) dynamic_resolution: DynamicResolution,
    pub(crate) min_scale: Option<MinScale>,
    pub(crate) prefer: Preference,
    pub(crate) scale: Option<DevicePixelRatio>,
    pub(crate) theme: Theme,
    pub(crate) color_correction: ColorCorrection,
    pub(crate) mouse: bool,
    pub(crate) log_file: Option<PathBuf>,
    pub(crate) log_level: Option<LogLevel>,
    /// Optional frame-trace output path (set via `TGK_TRACE` only).
    pub(crate) trace: Option<PathBuf>,
}

impl GlobalArgs {
    pub(crate) fn resolve(
        self,
        var: impl Fn(&str) -> Option<OsString>,
    ) -> Result<GlobalOptions, EnvError> {
        let log_level = match LogLevel::from_verbosity(self.verbosity) {
            Some(level) => Some(level),
            None => or_env(None, "TGK_LOG", &var)?,
        };
        let no_mouse =
            self.no_mouse || or_env::<Switch>(None, "TGK_NO_MOUSE", &var)?.is_some_and(|on| on.0);
        Ok(GlobalOptions {
            transport: or_env(self.transport, "TGK_TRANSPORT", &var)?.unwrap_or_default(),
            max_fps: or_env(self.max_fps, "TGK_MAX_FPS", &var)?,
            dynamic_resolution: or_env(self.dynamic_resolution, "TGK_DYNAMIC_RESOLUTION", &var)?
                .unwrap_or_default(),
            min_scale: or_env(self.min_scale, "TGK_MIN_SCALE", &var)?,
            prefer: or_env(self.prefer, "TGK_PREFER", &var)?.unwrap_or_default(),
            scale: or_env(self.scale, "TGK_SCALE", &var)?,
            theme: or_env(self.theme, "TGK_THEME", &var)?.unwrap_or_default(),
            color_correction: or_env(self.color_correction, "TGK_COLOR_CORRECTION", &var)?
                .unwrap_or_default(),
            mouse: !no_mouse,
            log_file: or_env_path(self.log_file, "TGK_LOG_FILE", &var),
            log_level,
            trace: or_env_path(None, "TGK_TRACE", &var),
        })
    }
}

pub(crate) fn parser() -> impl Parser<GlobalArgs> {
    let transport = argument::<Transport>(
        long("transport").help(
            "How pixel data is sent to the terminal: auto, shm, file, or inline\n \
             [default: auto] [env: TGK_TRANSPORT]",
        ),
        "MODE",
    )
    .optional();
    let max_fps = long("max-fps")
        .help("Maximum frame rate, from 1 to 1000\n [default: 60] [env: TGK_MAX_FPS]")
        .argument::<MaxFps>("FPS")
        .optional();
    let dynamic_resolution = argument::<DynamicResolution>(
        long("dynamic-resolution").help(
            "Temporarily reduce resolution during heavy motion: auto, on, or off\n \
             [default: auto] [env: TGK_DYNAMIC_RESOLUTION]",
        ),
        "MODE",
    )
    .optional();
    let min_scale = long("min-scale")
        .help(
            "Minimum resolution scale for dynamic resolution, from 0 (exclusive) to 1\n \
             [default: 0.35] [env: TGK_MIN_SCALE]",
        )
        .argument::<MinScale>("FACTOR")
        .optional();
    let prefer = argument::<Preference>(
        long("prefer").help(
            "What to prioritize under load: smoothness (lower resolution first) or sharpness \
             (lower frame rate first)\n [default: smoothness] [env: TGK_PREFER]",
        ),
        "MODE",
    )
    .optional();
    let scale = long("scale")
        .help(
            "Device pixels per CSS pixel for web content\n \
             [default: auto from cell size, or 1 with --output] [env: TGK_SCALE]",
        )
        .argument::<DevicePixelRatio>("RATIO")
        .optional();
    let theme = argument::<Theme>(
        long("theme").help(
            "Color theme for rendered content: auto, dark, or light\n \
             [default: auto] [env: TGK_THEME]",
        ),
        "THEME",
    )
    .optional();
    let color_correction = argument::<ColorCorrection>(
        long("color-correction").help(
            "Convert colors for Display P3 terminals: auto (Ghostty on macOS), off, or p3\n \
             [default: auto] [env: TGK_COLOR_CORRECTION]",
        ),
        "MODE",
    )
    .optional();
    let no_mouse = long("no-mouse")
        .help("Disable mouse capture and leave mouse input to the terminal\n [env: TGK_NO_MOUSE]")
        .switch();
    let log_file = long("log")
        .help("Write log output to FILE\n [env: TGK_LOG_FILE]")
        .argument::<PathBuf>("FILE")
        .complete_shell(FILE)
        .optional();
    let verbosity = short('v')
        .long("verbose")
        .help(
            "Increase log verbosity (-v info, -vv debug, -vvv trace)\n \
             [env: TGK_LOG=error|warn|info|debug|trace]",
        )
        .req_flag(())
        .count();
    construct!(GlobalArgs {
        transport,
        max_fps,
        dynamic_resolution,
        min_scale,
        prefer,
        scale,
        theme,
        color_correction,
        no_mouse,
        log_file,
        verbosity,
    })
    .group_help("Global options:")
    .custom_usage("[OPTIONS]")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnvError {
    name: &'static str,
    value: OsString,
    expected: &'static str,
}

impl fmt::Display for EnvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid value `{}` for {}: {}",
            self.value.to_string_lossy(),
            self.name,
            self.expected
        )
    }
}

impl std::error::Error for EnvError {}

fn or_env<T>(
    value: Option<T>,
    name: &'static str,
    var: &impl Fn(&str) -> Option<OsString>,
) -> Result<Option<T>, EnvError>
where
    T: FromStr<Err = &'static str>,
{
    if value.is_some() {
        return Ok(value);
    }
    let Some(raw) = var(name).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    let parsed = match raw.to_str() {
        Some(text) => text.parse(),
        None => Err("expected valid UTF-8"),
    };
    parsed.map(Some).map_err(|expected| EnvError {
        name,
        value: raw,
        expected,
    })
}

fn or_env_path(
    value: Option<PathBuf>,
    name: &'static str,
    var: &impl Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    value.or_else(|| var(name).filter(|raw| !raw.is_empty()).map(PathBuf::from))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Switch(bool);

impl FromStr for Switch {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "1" | "true" | "yes" | "on" => Ok(Self(true)),
            "0" | "false" | "no" | "off" => Ok(Self(false)),
            _ => Err("expected 1, true, yes, or on (or 0, false, no, or off)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let vars: Vec<(String, OsString)> = vars
            .iter()
            .map(|&(name, value)| (name.to_owned(), value.into()))
            .collect();
        move |name| {
            vars.iter()
                .find(|(var, _)| var == name)
                .map(|(_, value)| value.clone())
        }
    }

    fn defaults() -> GlobalOptions {
        GlobalOptions {
            transport: Transport::Auto,
            max_fps: None,
            dynamic_resolution: DynamicResolution::Auto,
            min_scale: None,
            prefer: Preference::Smoothness,
            scale: None,
            theme: Theme::Auto,
            color_correction: ColorCorrection::Auto,
            mouse: true,
            log_file: None,
            log_level: None,
            trace: None,
        }
    }

    #[test]
    fn defaults_apply_when_nothing_is_set() {
        assert_eq!(GlobalArgs::default().resolve(env(&[])), Ok(defaults()));
    }

    #[test]
    fn environment_fills_in_every_option() {
        let resolved = GlobalArgs::default()
            .resolve(env(&[
                ("TGK_TRANSPORT", "inline"),
                ("TGK_MAX_FPS", "30"),
                ("TGK_DYNAMIC_RESOLUTION", "off"),
                ("TGK_MIN_SCALE", "0.5"),
                ("TGK_PREFER", "sharpness"),
                ("TGK_SCALE", "2"),
                ("TGK_THEME", "dark"),
                ("TGK_COLOR_CORRECTION", "p3"),
                ("TGK_NO_MOUSE", "1"),
                ("TGK_LOG_FILE", "/tmp/tg.log"),
                ("TGK_LOG", "debug"),
                ("TGK_TRACE", "/tmp/trace.json"),
            ]))
            .unwrap();
        assert_eq!(
            resolved,
            GlobalOptions {
                transport: Transport::Inline,
                max_fps: Some("30".parse().unwrap()),
                dynamic_resolution: DynamicResolution::Off,
                min_scale: Some("0.5".parse().unwrap()),
                prefer: Preference::Sharpness,
                scale: Some("2".parse().unwrap()),
                theme: Theme::Dark,
                color_correction: ColorCorrection::DisplayP3,
                mouse: false,
                log_file: Some("/tmp/tg.log".into()),
                log_level: Some(LogLevel::Debug),
                trace: Some("/tmp/trace.json".into()),
            }
        );
    }

    #[test]
    fn command_line_wins_and_invalid_variables_it_overrides_are_ignored() {
        let args = GlobalArgs {
            transport: Some(Transport::SharedMemory),
            theme: Some(Theme::Light),
            no_mouse: true,
            log_file: Some("cli.log".into()),
            verbosity: 1,
            ..GlobalArgs::default()
        };
        let resolved = args
            .resolve(env(&[
                ("TGK_TRANSPORT", "carrier-pigeon"),
                ("TGK_THEME", "dark"),
                ("TGK_NO_MOUSE", "maybe"),
                ("TGK_LOG_FILE", "env.log"),
                ("TGK_LOG", "loud"),
            ]))
            .unwrap();
        assert_eq!(resolved.transport, Transport::SharedMemory);
        assert_eq!(resolved.theme, Theme::Light);
        assert!(!resolved.mouse);
        assert_eq!(resolved.log_file, Some("cli.log".into()));
        assert_eq!(resolved.log_level, Some(LogLevel::Info));
    }

    #[test]
    fn empty_variables_count_as_unset() {
        let names = [
            "TGK_TRANSPORT",
            "TGK_MAX_FPS",
            "TGK_DYNAMIC_RESOLUTION",
            "TGK_MIN_SCALE",
            "TGK_PREFER",
            "TGK_SCALE",
            "TGK_THEME",
            "TGK_NO_MOUSE",
            "TGK_LOG_FILE",
            "TGK_LOG",
            "TGK_LADYBIRD_HOST",
            "TGK_TRACE",
        ];
        let vars: Vec<(&str, &str)> = names.iter().map(|&name| (name, "")).collect();
        assert_eq!(GlobalArgs::default().resolve(env(&vars)), Ok(defaults()));
    }

    #[test]
    fn invalid_variables_are_reported_with_what_was_expected() {
        let error = GlobalArgs::default()
            .resolve(env(&[("TGK_MAX_FPS", "fast")]))
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid value `fast` for TGK_MAX_FPS: expected a whole number from 1 to 1000"
        );
        for (name, value) in [
            ("TGK_TRANSPORT", "carrier-pigeon"),
            ("TGK_DYNAMIC_RESOLUTION", "sometimes"),
            ("TGK_MIN_SCALE", "2"),
            ("TGK_PREFER", "both"),
            ("TGK_SCALE", "0"),
            ("TGK_THEME", "dark mode"),
            ("TGK_NO_MOUSE", "maybe"),
            ("TGK_LOG", "loud"),
        ] {
            let error = GlobalArgs::default()
                .resolve(env(&[(name, value)]))
                .unwrap_err();
            assert_eq!((error.name, error.value.to_str()), (name, Some(value)));
        }
    }

    #[test]
    fn switch_variables() {
        for (value, mouse) in [
            ("1", false),
            ("true", false),
            ("on", false),
            ("0", true),
            ("no", true),
        ] {
            let resolved = GlobalArgs::default()
                .resolve(env(&[("TGK_NO_MOUSE", value)]))
                .unwrap();
            assert_eq!(resolved.mouse, mouse, "TGK_NO_MOUSE={value}");
        }
    }

    #[test]
    fn verbosity_wins_over_the_log_variable() {
        let resolve = |verbosity, level| {
            GlobalArgs {
                verbosity,
                ..GlobalArgs::default()
            }
            .resolve(env(&[("TGK_LOG", level)]))
            .unwrap()
            .log_level
        };
        assert_eq!(resolve(0, "warn"), Some(LogLevel::Warn));
        assert_eq!(resolve(2, "warn"), Some(LogLevel::Debug));
        assert_eq!(resolve(0, ""), None);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_values() {
        use std::os::unix::ffi::OsStringExt;

        let raw = OsString::from_vec(vec![b'/', 0xff]);
        let var = |name: &str| (name.starts_with("TGK_")).then(|| raw.clone());
        let error = GlobalArgs::default().resolve(var).unwrap_err();
        assert_eq!(error.expected, "expected valid UTF-8");

        // Paths do not have to be valid UTF-8.
        let paths_only = |name: &str| name.ends_with("_FILE").then(|| raw.clone());
        let resolved = GlobalArgs::default().resolve(paths_only).unwrap();
        assert_eq!(resolved.log_file, Some(PathBuf::from(raw.clone())));
    }
}
