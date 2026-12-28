//! Resolves background, foreground, and light/dark scheme for `tg serve` views.
//!
//! Because `tg serve` does not own the terminal, it reads terminal color configs directly
//! (Ghostty, kitty, Herdr, cmux) and reacts to macOS appearance changes, while honoring client
//! overrides and `--theme`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use tgk::json::Json;
use tgk::term::GhosttyApp;
use tgk::{ColorScheme, Rgba8};

use super::protocol::{parse_color, parse_scheme};

const MAX_INCLUDE_DEPTH: u8 = 8;
const CMUX_BUNDLE: &str = "com.cmuxterm.app";

const HERDR_PRESETS: [(&str, Rgba8, Rgba8); 4] = [
    (
        "graphite",
        Rgba8::opaque(0x17, 0x19, 0x1d),
        Rgba8::opaque(0xd2, 0xd4, 0xd9),
    ),
    (
        "ink",
        Rgba8::opaque(0x11, 0x17, 0x20),
        Rgba8::opaque(0xcd, 0xd6, 0xe4),
    ),
    (
        "moss",
        Rgba8::opaque(0x15, 0x1c, 0x19),
        Rgba8::opaque(0xcd, 0xd7, 0xce),
    ),
    ("paper", Rgba8::WHITE, Rgba8::opaque(0x25, 0x27, 0x2c)),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Colors {
    pub(crate) scheme: ColorScheme,
    pub(crate) background: Rgba8,
    pub(crate) foreground: Rgba8,
    pub(crate) source: Source,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Client,
    Ghostty,
    Kitty,
    Herdr,
    Cmux,
    Guess,
}

impl Source {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Ghostty => "ghostty",
            Self::Kitty => "kitty",
            Self::Herdr => "herdr",
            Self::Cmux => "cmux",
            Self::Guess => "guess",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Asked {
    /// Forced via `--theme`; takes precedence over background-inferred scheme.
    pub(crate) forced: Option<ColorScheme>,
    pub(crate) background: Option<Rgba8>,
    pub(crate) scheme: Option<ColorScheme>,
}

pub(crate) fn resolve(
    asked: Asked,
    appearance: Option<ColorScheme>,
    terminal: Option<TerminalColors>,
) -> Colors {
    let terminal = terminal.filter(|_| asked.background.is_none());
    let (background, source) = match (asked.background, terminal) {
        (Some(background), _) => (Some(background), Source::Client),
        (None, Some(terminal)) => (Some(terminal.background), terminal.source),
        (None, None) => (None, Source::Guess),
    };
    let scheme = asked
        .forced
        .or_else(|| background.map(ColorScheme::for_background))
        .or(asked.scheme)
        .or(appearance)
        .unwrap_or(ColorScheme::Dark);
    let (default_background, default_foreground) = match scheme {
        ColorScheme::Dark => (
            Rgba8::opaque(0x1e, 0x1e, 0x1e),
            Rgba8::opaque(0xe6, 0xe6, 0xe6),
        ),
        ColorScheme::Light => (Rgba8::WHITE, Rgba8::opaque(0x1f, 0x23, 0x28)),
    };
    Colors {
        scheme,
        background: background.unwrap_or(default_background),
        foreground: terminal.map_or(default_foreground, |terminal| terminal.foreground),
        source,
    }
}

pub(crate) fn drawn_by_ghostty() -> bool {
    Environment::current().terminal.drawn_by_ghostty()
}

pub(crate) fn system_appearance() -> Option<ColorScheme> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    // `AppleInterfaceStyle` is only set when macOS dark mode is active.
    let dark =
        user_default("-g", "AppleInterfaceStyle").is_some_and(|style| style.contains("Dark"));
    Some(if dark {
        ColorScheme::Dark
    } else {
        ColorScheme::Light
    })
}

fn user_default(domain: &str, key: &str) -> Option<String> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let output = Command::new("defaults")
        .args(["read", domain, key])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TerminalColors {
    background: Rgba8,
    foreground: Rgba8,
    source: Source,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Terminal {
    Herdr,
    Cmux,
    Ghostty,
    Kitty,
    #[default]
    Other,
}

impl Terminal {
    // Ghostty and cmux render image pixels as Display P3 on macOS; Herdr uses libghostty-vt but
    // draws images in the same color space as cells.
    fn drawn_by_ghostty(self) -> bool {
        matches!(self, Self::Ghostty | Self::Cmux)
    }
}

#[derive(Debug, Clone, Default)]
struct Environment {
    home: Option<PathBuf>,
    xdg_config: Option<PathBuf>,
    ghostty_resources: Option<PathBuf>,
    kitty_config: Option<PathBuf>,
    herdr_home: Option<PathBuf>,
    cmux_bundle: Option<String>,
    terminal: Terminal,
}

impl Environment {
    fn current() -> Self {
        Self::from_variables(|name| std::env::var_os(name))
    }

    fn from_variables(variable: impl Fn(&str) -> Option<OsString>) -> Self {
        let session = tgk::term::Environment::from_vars(&variable);
        let var = |name| variable(name).filter(|value| !value.is_empty());
        let term = session.term.as_deref();
        let ghostty = session
            .term_program
            .as_deref()
            .is_some_and(|program| program.eq_ignore_ascii_case("ghostty"))
            || var("GHOSTTY_RESOURCES_DIR").is_some()
            || term == Some("xterm-ghostty");
        let kitty = var("KITTY_WINDOW_ID").is_some() || term == Some("xterm-kitty");
        let terminal = match session.ghostty_app() {
            Some(GhosttyApp::Cmux) => Terminal::Cmux,
            Some(GhosttyApp::Herdr) => Terminal::Herdr,
            _ if ghostty => Terminal::Ghostty,
            _ if kitty => Terminal::Kitty,
            _ => Terminal::Other,
        };
        Self {
            home: var("HOME").map(PathBuf::from),
            xdg_config: var("XDG_CONFIG_HOME").map(PathBuf::from),
            ghostty_resources: var("GHOSTTY_RESOURCES_DIR").map(PathBuf::from),
            kitty_config: var("KITTY_CONFIG_DIRECTORY").map(PathBuf::from),
            herdr_home: var("HERDR_APP_HOME").map(PathBuf::from),
            cmux_bundle: var("CMUX_BUNDLE_ID").and_then(|bundle| bundle.into_string().ok()),
            terminal,
        }
    }

    fn config_home(&self) -> Option<PathBuf> {
        self.xdg_config
            .clone()
            .or_else(|| self.home.as_ref().map(|home| home.join(".config")))
    }

    fn cmux_bundle(&self) -> &str {
        self.cmux_bundle.as_deref().unwrap_or(CMUX_BUNDLE)
    }
}

/// Reads colors from the active terminal's configuration. May shell out to `defaults` for cmux, so
/// call off the main loop on appearance updates.
pub(crate) fn terminal_colors(appearance: Option<ColorScheme>) -> Option<TerminalColors> {
    let environment = &Environment::current();
    match environment.terminal {
        Terminal::Herdr => {
            let home = environment
                .herdr_home
                .clone()
                .or_else(|| Some(environment.config_home()?.join("herdr-app")))?;
            Some(herdr(&home, appearance))
        }
        Terminal::Cmux => {
            let bundle = environment.cmux_bundle();
            cmux(appearance, environment, |key| user_default(bundle, key))
        }
        Terminal::Ghostty => ghostty(appearance, environment),
        Terminal::Kitty => kitty(environment),
        Terminal::Other => None,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Settings {
    background: Option<Rgba8>,
    foreground: Option<Rgba8>,
    theme: Option<String>,
    /// True if the config sets any terminal color (including palette, cursor, or selection).
    colored: bool,
    /// True if the config sets a background color that `config_color` couldn't parse.
    unread: bool,
}

fn ghostty_files(environment: &Environment) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Some(config) = environment.config_home() {
        files.push(config.join("ghostty/config"));
        files.push(config.join("ghostty/config.ghostty"));
    }
    if let Some(home) = &environment.home {
        let support = home.join("Library/Application Support/com.mitchellh.ghostty");
        files.push(support.join("config"));
        files.push(support.join("config.ghostty"));
    }
    files
}

/// Loads `files` in Ghostty's order: files named by `config-file` are loaded after all the files
/// that name them so they win, and each is loaded once.
fn ghostty_settings(files: &[PathBuf]) -> Settings {
    let mut settings = Settings::default();
    let mut named = Vec::new();
    for file in files {
        named.extend(read_config(file, &mut settings, ConfigSyntax::Ghostty, 0));
    }
    let mut next = 0;
    while let Some(file) = named.get(next).cloned() {
        if !named[..next].contains(&file) {
            named.extend(read_config(&file, &mut settings, ConfigSyntax::Ghostty, 0));
        }
        next += 1;
    }
    settings
}

fn ghostty(appearance: Option<ColorScheme>, environment: &Environment) -> Option<TerminalColors> {
    let settings = ghostty_settings(&ghostty_files(environment));
    ghostty_colors(&settings, appearance, environment, Source::Ghostty)
}

fn ghostty_colors(
    settings: &Settings,
    appearance: Option<ColorScheme>,
    environment: &Environment,
    source: Source,
) -> Option<TerminalColors> {
    let theme = settings
        .theme
        .as_deref()
        .and_then(|theme| ghostty_theme_colors(pick_theme(theme, appearance), environment))
        .unwrap_or_default();
    if settings.unread || (settings.background.is_none() && theme.unread) {
        return None;
    }
    Some(TerminalColors {
        // Fallback to Ghostty's built-in defaults.
        background: settings
            .background
            .or(theme.background)
            .unwrap_or(Rgba8::opaque(0x28, 0x2c, 0x34)),
        foreground: settings
            .foreground
            .or(theme.foreground)
            .unwrap_or(Rgba8::WHITE),
        source,
    })
}

fn ghostty_theme_colors(name: &str, environment: &Environment) -> Option<Settings> {
    let file = ghostty_theme(name, environment)?;
    let mut colors = Settings::default();
    read_config(&file, &mut colors, ConfigSyntax::Ghostty, 0);
    Some(colors)
}

// Parses Ghostty's `theme` value (single name or `light:A,dark:B`) and returns the theme name.
fn pick_theme(theme: &str, appearance: Option<ColorScheme>) -> &str {
    let mut light = None;
    let mut dark = None;
    for part in theme.split(',') {
        match part.trim().split_once(':') {
            Some((key, name)) if key.trim() == "light" => light = Some(name.trim()),
            Some((key, name)) if key.trim() == "dark" => dark = Some(name.trim()),
            _ => {}
        }
    }
    match (light, dark) {
        (Some(light), Some(dark)) => match appearance {
            Some(ColorScheme::Light) => light,
            _ => dark,
        },
        (Some(one), None) | (None, Some(one)) => one,
        (None, None) => theme.trim(),
    }
}

fn ghostty_theme(name: &str, environment: &Environment) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    if Path::new(name).is_absolute() {
        return Some(PathBuf::from(name));
    }
    let mut places = Vec::new();
    if let Some(config) = environment.config_home() {
        places.push(config.join("ghostty/themes"));
    }
    if let Some(resources) = &environment.ghostty_resources {
        places.push(resources.join("themes"));
    }
    places.push(PathBuf::from(
        "/Applications/Ghostty.app/Contents/Resources/ghostty/themes",
    ));
    places
        .into_iter()
        .map(|place| place.join(name))
        .find(|file| file.is_file())
}

// Resolves cmux colors: Ghostty config + cmux's own config override, falling back to cmux's
// adaptive Apple System Colors theme unless disabled or any color/theme is set.
fn cmux(
    appearance: Option<ColorScheme>,
    environment: &Environment,
    setting: impl Fn(&str) -> Option<String>,
) -> Option<TerminalColors> {
    let fixed = setting("appearanceMode").as_deref().and_then(parse_scheme);
    let appearance = fixed.or(appearance);
    let mut files = ghostty_files(environment);
    files.extend(cmux_config(environment));
    let config = ghostty_settings(&files);
    if config.theme.is_some()
        || config.colored
        || setting("terminal.adaptiveDefaultTheme").as_deref() == Some("0")
    {
        return ghostty_colors(&config, appearance, environment, Source::Cmux);
    }
    let (name, background, foreground) = match appearance {
        Some(ColorScheme::Light) => (
            "Apple System Colors Light",
            Rgba8::opaque(0xfe, 0xff, 0xff),
            Rgba8::BLACK,
        ),
        _ => (
            "Apple System Colors",
            Rgba8::opaque(0x1e, 0x1e, 0x1e),
            Rgba8::WHITE,
        ),
    };
    let theme = ghostty_theme_colors(name, environment).unwrap_or_default();
    Some(TerminalColors {
        background: theme.background.unwrap_or(background),
        foreground: theme.foreground.unwrap_or(foreground),
        source: Source::Cmux,
    })
}

fn cmux_config(environment: &Environment) -> Option<PathBuf> {
    let support = environment
        .home
        .as_ref()?
        .join("Library/Application Support");
    [environment.cmux_bundle(), CMUX_BUNDLE]
        .into_iter()
        .flat_map(|bundle| ["config.ghostty", "config"].map(|name| support.join(bundle).join(name)))
        .find(|file| std::fs::metadata(file).is_ok_and(|file| file.is_file() && file.len() > 0))
}

// Resolves Herdr colors by precedence: layout state pick > layout theme > user settings > default
// preset, with color overrides layered on top.
fn herdr(home: &Path, appearance: Option<ColorScheme>) -> TerminalColors {
    let settings = read_json(&home.join("settings.json"));
    let layouts = home.join("layouts");
    let shown = read_json(&home.join("shared.json"))
        .and_then(|shared| Some(shared.get("layout")?.as_str()?.to_owned()))
        .filter(|name| layouts.join(format!("{name}.json")).is_file())
        .unwrap_or_else(|| "main".to_owned());
    let layout = read_json(&layouts.join(format!("{shown}.json")));
    let picked = read_json(&layouts.join(".state").join(format!("{shown}.json")));
    let field = |json: &Option<Json>, key: &str| -> Option<Json> {
        json.as_ref()?
            .get(key)
            .filter(|value| **value != Json::Null)
            .cloned()
    };
    let fixed =
        field(&settings, "appearance").and_then(|appearance| parse_scheme(appearance.as_str()?));
    let dark = fixed.or(appearance) != Some(ColorScheme::Light);
    let themes = |json: &Option<Json>| match field(json, "theme")? {
        Json::String(name) => Some((name.clone(), name)),
        pair => {
            let side = |side| Some(pair.get(side)?.as_str()?.to_owned());
            Some((side("light")?, side("dark")?))
        }
    };
    let (light_theme, dark_theme) = themes(&picked)
        .or_else(|| themes(&layout))
        .or_else(|| themes(&settings))
        .unwrap_or_else(|| ("paper".to_owned(), "graphite".to_owned()));
    let name = if dark { &dark_theme } else { &light_theme };
    let (mut background, mut foreground, theme_colors) =
        herdr_theme(home, name).unwrap_or((HERDR_PRESETS[0].1, HERDR_PRESETS[0].2, None));
    for colors in [
        theme_colors,
        field(&settings, "colors"),
        field(&layout, "colors"),
    ]
    .iter()
    .flatten()
    {
        let color = |key| herdr_color(colors.get(key)?.as_str()?);
        background = color("background").unwrap_or(background);
        foreground = color("terminal_foreground").unwrap_or(foreground);
    }
    TerminalColors {
        background,
        foreground,
        source: Source::Herdr,
    }
}

fn herdr_theme(home: &Path, name: &str) -> Option<(Rgba8, Rgba8, Option<Json>)> {
    if let Some((_, background, foreground)) =
        HERDR_PRESETS.iter().find(|(preset, ..)| *preset == name)
    {
        return Some((*background, *foreground, None));
    }
    let theme = read_json(&home.join("themes").join(format!("{name}.json")))?;
    let color = |key| herdr_color(theme.get(key)?.as_str()?);
    Some((
        color("background")?,
        color("foreground")?,
        theme.get("colors").cloned(),
    ))
}

// Accepts `#rrggbb` or `#rrggbbaa`, discarding alpha to match Herdr's terminal rendering.
fn herdr_color(text: &str) -> Option<Rgba8> {
    let hex = text.trim().trim_start_matches('#');
    match hex.len() {
        6 | 8 => parse_color(hex.get(..6)?).ok(),
        _ => None,
    }
}

fn read_json(file: &Path) -> Option<Json> {
    Json::parse(&std::fs::read_to_string(file).ok()?).ok()
}

fn kitty(environment: &Environment) -> Option<TerminalColors> {
    let mut settings = Settings::default();
    let file = environment
        .kitty_config
        .clone()
        .or_else(|| environment.config_home().map(|config| config.join("kitty")))
        .map(|directory| directory.join("kitty.conf"));
    if let Some(file) = file {
        read_config(&file, &mut settings, ConfigSyntax::Kitty, 0);
    }
    if settings.unread {
        return None;
    }
    Some(TerminalColors {
        background: settings.background.unwrap_or(Rgba8::BLACK),
        foreground: settings
            .foreground
            .unwrap_or(Rgba8::opaque(0xdd, 0xdd, 0xdd)),
        source: Source::Kitty,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigSyntax {
    Ghostty,
    Kitty,
}

/// Reads `file` into `settings`, following kitty's `include` in place and returning any paths
/// named by Ghostty's `config-file`.
fn read_config(
    file: &Path,
    settings: &mut Settings,
    syntax: ConfigSyntax,
    depth: u8,
) -> Vec<PathBuf> {
    let mut named = Vec::new();
    if depth > MAX_INCLUDE_DEPTH {
        return named;
    }
    let Ok(text) = std::fs::read_to_string(file) else {
        return named;
    };
    let directory = file.parent().unwrap_or(Path::new("/"));
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = match syntax {
            ConfigSyntax::Ghostty => match line.split_once('=') {
                Some((key, value)) => (key.trim(), unquote(value.trim())),
                None => continue,
            },
            ConfigSyntax::Kitty => match line.split_once(char::is_whitespace) {
                Some((key, value)) => (key.trim(), value.trim()),
                None => continue,
            },
        };
        match (syntax, key) {
            (_, "background") => {
                settings.colored = true;
                settings.background = config_color(value);
                settings.unread = settings.background.is_none();
            }
            (_, "foreground") => {
                settings.colored = true;
                if let Some(color) = config_color(value) {
                    settings.foreground = Some(color);
                }
            }
            (
                ConfigSyntax::Ghostty,
                "bold-color"
                | "palette"
                | "cursor-color"
                | "cursor-text"
                | "selection-background"
                | "selection-foreground",
            ) => settings.colored = true,
            (ConfigSyntax::Ghostty, "theme") => settings.theme = Some(value.to_owned()),
            (ConfigSyntax::Ghostty, "config-file") => {
                // A leading `?` marks a file that may be missing.
                let path = unquote(value.strip_prefix('?').unwrap_or(value));
                if !path.is_empty() {
                    named.push(directory.join(expand_home(path)));
                }
            }
            (ConfigSyntax::Kitty, "include") => {
                let path = directory.join(expand_home(value));
                read_config(&path, settings, syntax, depth + 1);
            }
            _ => {}
        }
    }
    named
}

/// Parses colors accepted by Ghostty and kitty: hex with 1 to 4 digits per channel, `rgb:R/G/B`,
/// and only the names `black` and `white` (not other X11 names).
fn config_color(text: &str) -> Option<Rgba8> {
    let text = text.trim();
    if text.eq_ignore_ascii_case("black") {
        return Some(Rgba8::BLACK);
    }
    if text.eq_ignore_ascii_case("white") {
        return Some(Rgba8::WHITE);
    }
    let channels: Vec<&str> = if let Some(channels) = text.strip_prefix("rgb:") {
        channels.split('/').collect()
    } else {
        let hex = text.strip_prefix('#').unwrap_or(text);
        let digits = hex.len() / 3;
        (0..3)
            .map(|channel| hex.get(channel * digits..(channel + 1) * digits))
            .collect::<Option<_>>()
            .filter(|_| hex.len() == digits * 3)?
    };
    let channel = |digits: &str| {
        if !(1..=4).contains(&digits.len())
            || !digits.bytes().all(|digit| digit.is_ascii_hexdigit())
        {
            return None;
        }
        let value = u32::from_str_radix(digits, 16).ok()?;
        let most = (1 << (4 * digits.len())) - 1;
        u8::try_from((value * 255 + most / 2) / most).ok()
    };
    let [r, g, b] = channels[..] else {
        return None;
    };
    Some(Rgba8::opaque(channel(r)?, channel(g)?, channel(b)?))
}

fn unquote(value: &str) -> &str {
    value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(value)
}

fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(path),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("tg-serve-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, name: &str, text: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn ghostty_environment(scratch: &Scratch) -> Environment {
        Environment {
            home: Some(scratch.0.join("home")),
            xdg_config: Some(scratch.0.join("config")),
            ghostty_resources: Some(scratch.0.join("resources")),
            terminal: Terminal::Ghostty,
            ..Environment::default()
        }
    }

    #[test]
    fn ghostty_without_configuration_has_its_own_colors() {
        let scratch = Scratch::new("ghostty-bare");
        let colors = ghostty(Some(ColorScheme::Dark), &ghostty_environment(&scratch)).unwrap();
        assert_eq!(colors.background, Rgba8::opaque(0x28, 0x2c, 0x34));
        assert_eq!(colors.source, Source::Ghostty);
    }

    #[test]
    fn ghostty_themes_follow_the_appearance_and_give_way_to_set_colors() {
        let scratch = Scratch::new("ghostty-themes");
        scratch.write(
            "resources/themes/Paper",
            "background = #fbfaf7\nforeground = 1f2328\n",
        );
        scratch.write("resources/themes/Ink", "background = 101010\n");
        scratch.write(
            "config/ghostty/config",
            "# colors\ntheme = \"light:Paper,dark:Ink\"\nconfig-file = ?more\n",
        );
        let environment = ghostty_environment(&scratch);
        let light = ghostty(Some(ColorScheme::Light), &environment).unwrap();
        assert_eq!(light.background, Rgba8::opaque(0xfb, 0xfa, 0xf7));
        assert_eq!(light.foreground, Rgba8::opaque(0x1f, 0x23, 0x28));
        let dark = ghostty(Some(ColorScheme::Dark), &environment).unwrap();
        assert_eq!(dark.background, Rgba8::opaque(0x10, 0x10, 0x10));
        scratch.write("config/ghostty/more", "background = #123456\n");
        let set = ghostty(Some(ColorScheme::Dark), &environment).unwrap();
        assert_eq!(set.background, Rgba8::opaque(0x12, 0x34, 0x56));
        // macOS Application Support config overrides XDG config, though not the files it names.
        scratch.write(
            "home/Library/Application Support/com.mitchellh.ghostty/config.ghostty",
            "background = 654321\n",
        );
        let named = ghostty(Some(ColorScheme::Dark), &environment).unwrap();
        assert_eq!(named.background, set.background);
        scratch.write("config/ghostty/more", "");
        let last = ghostty(Some(ColorScheme::Dark), &environment).unwrap();
        assert_eq!(last.background, Rgba8::opaque(0x65, 0x43, 0x21));
    }

    #[test]
    fn themes_are_picked_by_appearance() {
        assert_eq!(pick_theme("Ink", None), "Ink");
        assert_eq!(
            pick_theme("dark: Ink , light: Paper", Some(ColorScheme::Light)),
            "Paper"
        );
        assert_eq!(pick_theme("light:Paper,dark:Ink", None), "Ink");
        assert_eq!(pick_theme("light:Paper", None), "Paper");
    }

    #[test]
    fn files_named_in_a_ghostty_configuration_go_over_it() {
        let scratch = Scratch::new("ghostty-files");
        let environment = ghostty_environment(&scratch);
        let background = || ghostty(None, &environment).unwrap().background;
        scratch.write(
            "config/ghostty/config",
            "config-file = one\nconfig-file = ?\"two\"\nbackground = 000000\n",
        );
        scratch.write(
            "config/ghostty/one",
            "background = 111111\nconfig-file = three\n",
        );
        assert_eq!(background(), Rgba8::opaque(0x11, 0x11, 0x11));
        scratch.write("config/ghostty/two", "background = 222222\n");
        assert_eq!(background(), Rgba8::opaque(0x22, 0x22, 0x22));
        // Nested `config-file` entries load after their parents, and each file is loaded once.
        scratch.write(
            "config/ghostty/three",
            "background = 333333\nconfig-file = one\n",
        );
        assert_eq!(background(), Rgba8::opaque(0x33, 0x33, 0x33));
    }

    #[test]
    fn colors_are_read_in_the_forms_terminals_take() {
        for (text, color) in [
            ("#fff", Some(Rgba8::WHITE)),
            ("1a2", Some(Rgba8::opaque(0x11, 0xaa, 0x22))),
            ("#102030", Some(Rgba8::opaque(0x10, 0x20, 0x30))),
            ("#100200300", Some(Rgba8::opaque(0x10, 0x20, 0x30))),
            ("#100020003000", Some(Rgba8::opaque(0x10, 0x20, 0x30))),
            ("rgb:ff/80/0", Some(Rgba8::opaque(0xff, 0x80, 0))),
            ("Black", Some(Rgba8::BLACK)),
            ("white", Some(Rgba8::WHITE)),
            ("papayawhip", None),
            ("#ffff", None),
            ("#éé", None),
            ("", None),
        ] {
            assert_eq!(config_color(text), color, "{text}");
        }
    }

    #[test]
    fn a_background_that_cannot_be_read_is_not_guessed_at() {
        let scratch = Scratch::new("unread");
        scratch.write("kitty/kitty.conf", "background papayawhip\n");
        let environment = Environment {
            kitty_config: Some(scratch.0.join("kitty")),
            ..Environment::default()
        };
        assert_eq!(kitty(&environment), None);
        scratch.write(
            "kitty/kitty.conf",
            "background papayawhip\nbackground #fff\n",
        );
        assert_eq!(kitty(&environment).unwrap().background, Rgba8::WHITE);
    }

    #[test]
    fn kitty_reads_its_configuration_and_includes() {
        let scratch = Scratch::new("kitty");
        scratch.write("kitty/theme.conf", "background #fafafa\n");
        scratch.write("kitty/kitty.conf", "font_size 13\ninclude theme.conf\n");
        let environment = Environment {
            kitty_config: Some(scratch.0.join("kitty")),
            terminal: Terminal::Kitty,
            ..Environment::default()
        };
        let colors = kitty(&environment).unwrap();
        assert_eq!(colors.background, Rgba8::opaque(0xfa, 0xfa, 0xfa));
        assert_eq!(colors.source, Source::Kitty);
    }

    fn cmux_environment(scratch: &Scratch) -> Environment {
        Environment {
            ghostty_resources: Some(scratch.0.join("cmux/Contents/Resources/ghostty")),
            terminal: Terminal::Cmux,
            ..ghostty_environment(scratch)
        }
    }

    fn cmux_settings<'a>(
        settings: &'a [(&'a str, &'a str)],
    ) -> impl Fn(&str) -> Option<String> + 'a {
        |name| {
            settings
                .iter()
                .find(|(setting, _)| *setting == name)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    const FOLLOWING: &[(&str, &str)] = &[("appearanceMode", "system")];
    const DARK: &[(&str, &str)] = &[("appearanceMode", "dark")];

    #[test]
    fn cmux_draws_in_its_own_theme_for_the_appearance_where_nothing_sets_colors() {
        let scratch = Scratch::new("cmux-default");
        scratch.write(
            "cmux/Contents/Resources/ghostty/themes/Apple System Colors Light",
            "background = #feffff\nforeground = #000000\n",
        );
        scratch.write(
            "cmux/Contents/Resources/ghostty/themes/Apple System Colors",
            "background = #1e1e1e\nforeground = #ffffff\n",
        );
        scratch.write(
            "home/Library/Application Support/com.mitchellh.ghostty/config.ghostty",
            "unfocused-split-opacity = 0.9\n",
        );
        let environment = cmux_environment(&scratch);
        let light = cmux(
            Some(ColorScheme::Light),
            &environment,
            cmux_settings(FOLLOWING),
        )
        .unwrap();
        assert_eq!(light.background, Rgba8::opaque(0xfe, 0xff, 0xff));
        assert_eq!(light.foreground, Rgba8::BLACK);
        assert_eq!(light.source, Source::Cmux);
        let dark = cmux(Some(ColorScheme::Light), &environment, cmux_settings(DARK)).unwrap();
        assert_eq!(dark.background, Rgba8::opaque(0x1e, 0x1e, 0x1e));
        let bare = cmux(
            Some(ColorScheme::Light),
            &ghostty_environment(&scratch),
            cmux_settings(&[]),
        )
        .unwrap();
        assert_eq!(bare.background, Rgba8::opaque(0xfe, 0xff, 0xff));
    }

    #[test]
    fn cmux_draws_in_ghosttys_colors_where_they_are_set_or_its_own_are_turned_off() {
        let scratch = Scratch::new("cmux-set");
        let environment = cmux_environment(&scratch);
        let off = cmux(
            Some(ColorScheme::Light),
            &environment,
            cmux_settings(&[("terminal.adaptiveDefaultTheme", "0")]),
        )
        .unwrap();
        assert_eq!(off.background, Rgba8::opaque(0x28, 0x2c, 0x34));
        // Any color directive disables cmux's adaptive default theme without querying it.
        scratch.write("config/ghostty/config", "palette = 0=#000000\n");
        let palette = cmux(Some(ColorScheme::Light), &environment, |name: &str| {
            assert_eq!(name, "appearanceMode");
            None
        })
        .unwrap();
        assert_eq!(palette.background, Rgba8::opaque(0x28, 0x2c, 0x34));
        scratch.write("config/ghostty/config", "");
        scratch.write(
            "cmux/Contents/Resources/ghostty/themes/Latte",
            "background = #eff1f5\n",
        );
        scratch.write(
            "cmux/Contents/Resources/ghostty/themes/Mocha",
            "background = #1e1e2e\n",
        );
        scratch.write(
            "home/Library/Application Support/com.cmuxterm.app/config.ghostty",
            "theme = light:Latte,dark:Mocha\n",
        );
        let light = cmux(
            Some(ColorScheme::Light),
            &environment,
            cmux_settings(FOLLOWING),
        )
        .unwrap();
        assert_eq!(light.background, Rgba8::opaque(0xef, 0xf1, 0xf5));
        let fixed = cmux(Some(ColorScheme::Light), &environment, cmux_settings(DARK)).unwrap();
        assert_eq!(fixed.background, Rgba8::opaque(0x1e, 0x1e, 0x2e));
        // Nightly builds fall back to the release cmux config until they have their own.
        let nightly = Environment {
            cmux_bundle: Some(format!("{CMUX_BUNDLE}.nightly")),
            ..cmux_environment(&scratch)
        };
        let released = cmux(Some(ColorScheme::Dark), &nightly, cmux_settings(FOLLOWING)).unwrap();
        assert_eq!(released.background, Rgba8::opaque(0x1e, 0x1e, 0x2e));
        scratch.write(
            "home/Library/Application Support/com.cmuxterm.app.nightly/config.ghostty",
            "background = #010203\n",
        );
        let own = cmux(Some(ColorScheme::Dark), &nightly, cmux_settings(FOLLOWING)).unwrap();
        assert_eq!(own.background, Rgba8::opaque(0x01, 0x02, 0x03));
    }

    #[test]
    fn herdr_draws_in_its_theme_for_the_appearance() {
        let scratch = Scratch::new("herdr-presets");
        let home = scratch.0.join("herdr-app");
        let background = |appearance| herdr(&home, appearance).background;
        let dark = herdr(&home, Some(ColorScheme::Dark));
        assert_eq!(dark.background, Rgba8::opaque(0x17, 0x19, 0x1d));
        assert_eq!(dark.foreground, Rgba8::opaque(0xd2, 0xd4, 0xd9));
        assert_eq!(dark.source, Source::Herdr);
        assert_eq!(background(Some(ColorScheme::Light)), Rgba8::WHITE);
        scratch.write(
            "herdr-app/settings.json",
            r#"{"zoom": 1, "appearance": "dark"}"#,
        );
        let fixed = herdr(&home, Some(ColorScheme::Light));
        assert_eq!(fixed.background, Rgba8::opaque(0x17, 0x19, 0x1d));
        scratch.write(
            "herdr-app/settings.json",
            r#"{"theme": {"light": "paper", "dark": "ink"}}"#,
        );
        assert_eq!(
            background(Some(ColorScheme::Dark)),
            Rgba8::opaque(0x11, 0x17, 0x20)
        );
        assert_eq!(background(Some(ColorScheme::Light)), Rgba8::WHITE);
        scratch.write("herdr-app/settings.json", r#"{"theme": "moss"}"#);
        let one = herdr(&home, Some(ColorScheme::Light));
        assert_eq!(one.background, Rgba8::opaque(0x15, 0x1c, 0x19));
    }

    #[test]
    fn herdrs_layouts_picks_theme_files_and_colors_go_over_the_persons() {
        let scratch = Scratch::new("herdr-layouts");
        let home = scratch.0.join("herdr-app");
        let background = |appearance| herdr(&home, appearance).background;
        scratch.write(
            "herdr-app/settings.json",
            r##"{"appearance": "dark", "theme": "moss", "colors": {"accent": "#ffffff"}}"##,
        );
        scratch.write("herdr-app/layouts/main.json", r#"{"id": "root"}"#);
        assert_eq!(background(None), Rgba8::opaque(0x15, 0x1c, 0x19));
        scratch.write("herdr-app/shared.json", r#"{"layout": "terminals"}"#);
        scratch.write(
            "herdr-app/layouts/terminals.json",
            r##"{"id": "root", "theme": "graphite", "colors": {"background": "#131619"}}"##,
        );
        assert_eq!(background(None), Rgba8::opaque(0x13, 0x16, 0x19));
        scratch.write(
            "herdr-app/themes/sea.json",
            r##"{"background": "#102030", "foreground": "#c0d0e0", "colors": {"terminal_foreground": "#eeeeee"}}"##,
        );
        scratch.write(
            "herdr-app/layouts/.state/terminals.json",
            r#"{"theme": "sea"}"#,
        );
        let picked = herdr(&home, None);
        assert_eq!(picked.background, Rgba8::opaque(0x13, 0x16, 0x19));
        assert_eq!(picked.foreground, Rgba8::opaque(0xee, 0xee, 0xee));
        scratch.write(
            "herdr-app/layouts/terminals.json",
            r#"{"id": "root", "theme": "graphite"}"#,
        );
        assert_eq!(background(None), Rgba8::opaque(0x10, 0x20, 0x30));
        // Incomplete light/dark theme objects are ignored in favor of the layout theme.
        scratch.write(
            "herdr-app/layouts/.state/terminals.json",
            r#"{"theme": {"dark": "ink"}}"#,
        );
        assert_eq!(background(None), Rgba8::opaque(0x17, 0x19, 0x1d));
        scratch.write("herdr-app/shared.json", r#"{"layout": "gone"}"#);
        scratch.write("herdr-app/settings.json", r#"{"theme": "gone"}"#);
        assert_eq!(
            background(Some(ColorScheme::Light)),
            Rgba8::opaque(0x17, 0x19, 0x1d)
        );
        assert_eq!(
            herdr_color("#11223344"),
            Some(Rgba8::opaque(0x11, 0x22, 0x33))
        );
        assert_eq!(herdr_color("112233"), Some(Rgba8::opaque(0x11, 0x22, 0x33)));
        assert_eq!(herdr_color("#1122"), None);
    }

    #[test]
    fn herdr_and_cmux_are_told_from_the_ghostty_they_say_they_are() {
        let terminal = |variables: &[(&str, &str)]| {
            Environment::from_variables(|name| {
                variables
                    .iter()
                    .find(|(variable, _)| *variable == name)
                    .map(|(_, value)| OsString::from(value))
            })
            .terminal
        };
        let ghostty = [
            ("TERM_PROGRAM", "ghostty"),
            (
                "GHOSTTY_RESOURCES_DIR",
                "/Applications/Ghostty.app/Contents/Resources/ghostty",
            ),
        ];
        assert_eq!(terminal(&ghostty), Terminal::Ghostty);
        assert_eq!(
            terminal(&[ghostty[0], ("HC_TERMINAL_ID", "t2")]),
            Terminal::Herdr
        );
        assert_eq!(
            terminal(&[ghostty[0], ghostty[1], ("CMUX_SURFACE_ID", "02D1AA85")]),
            Terminal::Cmux
        );
        // cmux launched from inside a Herdr terminal still takes precedence.
        assert_eq!(
            terminal(&[("HC_TERMINAL_ID", "t2"), ("CMUX_SURFACE_ID", "02D1AA85")]),
            Terminal::Cmux
        );
        assert_eq!(terminal(&[("TERM", "xterm-kitty")]), Terminal::Kitty);
        assert_eq!(terminal(&[("HC_TERMINAL_ID", "")]), Terminal::Other);
        assert!(Terminal::Ghostty.drawn_by_ghostty() && Terminal::Cmux.drawn_by_ghostty());
        assert!(!Terminal::Herdr.drawn_by_ghostty() && !Terminal::Kitty.drawn_by_ghostty());
    }

    #[test]
    fn the_client_and_the_theme_option_go_first() {
        let herdr = TerminalColors {
            background: Rgba8::opaque(0x17, 0x19, 0x1d),
            foreground: Rgba8::opaque(0xd2, 0xd4, 0xd9),
            source: Source::Herdr,
        };
        let terminal = resolve(Asked::default(), Some(ColorScheme::Light), Some(herdr));
        assert_eq!(terminal.background, herdr.background);
        assert_eq!(terminal.scheme, ColorScheme::Dark);
        assert_eq!(terminal.source, Source::Herdr);
        let background = Rgba8::opaque(0xff, 0xff, 0xf0);
        let asked = Asked {
            background: Some(background),
            ..Asked::default()
        };
        let colors = resolve(asked, None, Some(herdr));
        assert_eq!(colors.background, background);
        assert_eq!(colors.scheme, ColorScheme::Light);
        assert_eq!(colors.source, Source::Client);
        let forced = resolve(
            Asked {
                forced: Some(ColorScheme::Dark),
                ..asked
            },
            None,
            None,
        );
        assert_eq!(forced.scheme, ColorScheme::Dark);
    }
}
