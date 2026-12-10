//! Typed values for CLI options and `TGK_*` environment variables.
//!
//! Each type implements [`FromStr`] with a clear message describing valid inputs (used by bpaf and
//! the environment resolver), [`fmt::Display`] for canonical formatting, and [`Keywords`] for shell
//! completion where applicable.

use std::fmt;
use std::num::NonZeroU16;
use std::str::FromStr;
use std::time::Duration;

pub(crate) trait Keywords: FromStr<Err = &'static str> {
    const KEYWORDS: &'static [&'static str];
}

macro_rules! keywords {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident: $expected:literal {
            $( $(#[$variant_meta:meta])* $variant:ident = $keyword:literal, )+
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        $vis enum $name {
            $( $(#[$variant_meta])* $variant, )+
        }

        #[cfg(test)]
        impl $name {
            pub(crate) const ALL: &[Self] = &[$(Self::$variant),+];
        }

        impl FromStr for $name {
            type Err = &'static str;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                match text {
                    $( $keyword => Ok(Self::$variant), )+
                    _ => Err($expected),
                }
            }
        }

        impl Keywords for $name {
            const KEYWORDS: &'static [&'static str] = &[$($keyword),+];
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(match self {
                    $( Self::$variant => $keyword, )+
                })
            }
        }
    };
}

keywords! {
    #[derive(Default)]
    pub(crate) enum Transport: "expected auto, shm, file, or inline" {
        #[default]
        Auto = "auto",
        SharedMemory = "shm",
        TempFile = "file",
        Inline = "inline",
    }
}

keywords! {
    #[derive(Default)]
    pub(crate) enum DynamicResolution: "expected auto, on, or off" {
        /// Enabled for live and interactive sessions; never used for static output.
        #[default]
        Auto = "auto",
        On = "on",
        Off = "off",
    }
}

keywords! {
    #[derive(Default)]
    pub(crate) enum ColorCorrection: "expected auto, off, or p3" {
        /// Converts to Display P3 for Ghostty on macOS, which interprets image pixels as P3.
        #[default]
        Auto = "auto",
        Off = "off",
        DisplayP3 = "p3",
    }
}

keywords! {
    #[derive(Default)]
    pub(crate) enum Preference: "expected smoothness or sharpness" {
        #[default]
        Smoothness = "smoothness",
        Sharpness = "sharpness",
    }
}

keywords! {
    pub(crate) enum LogLevel: "expected error, warn, info, debug, or trace" {
        Error = "error",
        Warn = "warn",
        Info = "info",
        Debug = "debug",
        Trace = "trace",
    }
}

impl LogLevel {
    pub(crate) fn from_verbosity(count: usize) -> Option<Self> {
        match count {
            0 => None,
            1 => Some(Self::Info),
            2 => Some(Self::Debug),
            _ => Some(Self::Trace),
        }
    }
}

keywords! {
    pub(crate) enum Fit: "expected contain, width, height, or none" {
        Contain = "contain",
        Width = "width",
        Height = "height",
        None = "none",
    }
}

keywords! {
    pub(crate) enum ChartRenderer: "expected canvas or svg" {
        Canvas = "canvas",
        Svg = "svg",
    }
}

keywords! {
    pub(crate) enum Workload: "expected all, motion, partial, or text" {
        All = "all",
        Motion = "motion",
        Partial = "partial",
        Text = "text",
    }
}

keywords! {
    pub(crate) enum BenchRenderer: "expected synthetic or ladybird" {
        Synthetic = "synthetic",
        Ladybird = "ladybird",
    }
}

keywords! {
    #[derive(Default)]
    pub(crate) enum Theme: "expected auto, dark, or light" {
        #[default]
        Auto = "auto",
        Dark = "dark",
        Light = "light",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Wait {
    Load,
    Idle,
    Delay(Duration),
    Selector(String),
}

impl FromStr for Wait {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        const EXPECTED: &str =
            "expected load, idle, a delay in seconds (up to 24h), or a CSS selector";
        match text {
            "load" => Ok(Self::Load),
            "idle" => Ok(Self::Idle),
            // Valid CSS selectors never start with a numeric token, so treat these as delays.
            _ if starts_like_a_number(text) => seconds(text).map(Self::Delay).ok_or(EXPECTED),
            _ if text.trim().is_empty() => Err(EXPECTED),
            selector => Ok(Self::Selector(selector.to_owned())),
        }
    }
}

impl Keywords for Wait {
    const KEYWORDS: &'static [&'static str] = &["load", "idle"];
}

const MAX_DURATION: Duration = Duration::from_hours(24);

fn seconds(text: &str) -> Option<Duration> {
    text.parse::<f64>()
        .ok()
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .filter(|duration| *duration <= MAX_DURATION)
}

fn starts_like_a_number(text: &str) -> bool {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) if first.is_ascii_digit() => true,
        Some('-' | '+' | '.') => chars.next().is_some_and(|second| second.is_ascii_digit()),
        _ => false,
    }
}

impl fmt::Display for Wait {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Load => f.write_str("load"),
            Self::Idle => f.write_str("idle"),
            Self::Delay(delay) => delay.as_secs_f64().fmt(f),
            Self::Selector(selector) => f.write_str(selector),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CssSize {
    pub(crate) width: NonZeroU16,
    pub(crate) height: NonZeroU16,
}

impl CssSize {
    pub(crate) const fn new(width: u16, height: u16) -> Self {
        match (NonZeroU16::new(width), NonZeroU16::new(height)) {
            (Some(width), Some(height)) => Self { width, height },
            _ => panic!("CSS size dimensions must be non-zero"),
        }
    }
}

impl FromStr for CssSize {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        const EXPECTED: &str = "expected WIDTHxHEIGHT in CSS pixels (1–65535 each), e.g. 1280x800";
        let (width, height) = text.split_once('x').ok_or(EXPECTED)?;
        match (width.parse(), height.parse()) {
            (Ok(width), Ok(height)) => Ok(Self { width, height }),
            _ => Err(EXPECTED),
        }
    }
}

impl fmt::Display for CssSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MaxFps(NonZeroU16);

impl FromStr for MaxFps {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        text.parse::<NonZeroU16>()
            .ok()
            .filter(|fps| fps.get() <= 1000)
            .map(Self)
            .ok_or("expected a whole number from 1 to 1000")
    }
}

impl MaxFps {
    pub(crate) fn get(self) -> u16 {
        self.0.get()
    }
}

impl fmt::Display for MaxFps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MinScale(f32);

impl FromStr for MinScale {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        parse_f32(
            text,
            |scale| scale > 0.0 && scale <= 1.0,
            "expected a scale factor between 0 (exclusive) and 1, e.g. 0.35",
        )
        .map(Self)
    }
}

impl MinScale {
    pub(crate) fn get(self) -> f32 {
        self.0
    }
}

impl fmt::Display for MinScale {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct DevicePixelRatio(f32);

impl FromStr for DevicePixelRatio {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        parse_f32(
            text,
            |ratio| ratio > 0.0 && ratio <= 8.0,
            "expected a pixel ratio between 0 (exclusive) and 8, e.g. 2",
        )
        .map(Self)
    }
}

impl DevicePixelRatio {
    pub(crate) fn get(self) -> f32 {
        self.0
    }
}

impl fmt::Display for DevicePixelRatio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Page zoom factor (`tg web --zoom`), bounded to Ladybird's supported 0.3–5.0 range.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Zoom(f32);

impl FromStr for Zoom {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        parse_f32(
            text,
            |zoom| (0.3..=5.0).contains(&zoom),
            "expected a zoom factor from 0.3 to 5, e.g. 1.5",
        )
        .map(Self)
    }
}

impl Zoom {
    pub(crate) fn get(self) -> f32 {
        self.0
    }
}

impl fmt::Display for Zoom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

// NaN and infinities fail all bounded range checks in `valid`.
fn parse_f32(
    text: &str,
    valid: impl Fn(f32) -> bool,
    expected: &'static str,
) -> Result<f32, &'static str> {
    text.parse::<f32>()
        .ok()
        .filter(|value| valid(*value))
        .ok_or(expected)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Seconds(Duration);

impl FromStr for Seconds {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        seconds(text)
            .filter(|duration| !duration.is_zero())
            .map(Self)
            .ok_or("expected a positive number of seconds (up to 24h), e.g. 2.5")
    }
}

impl Seconds {
    pub(crate) fn get(self) -> Duration {
        self.0
    }
}

impl fmt::Display for Seconds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.as_secs_f64().fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_keywords<T>(all: &[T])
    where
        T: Keywords + fmt::Display + fmt::Debug + PartialEq + Copy,
    {
        let spelled: Vec<String> = all.iter().map(ToString::to_string).collect();
        assert_eq!(spelled, T::KEYWORDS);
        assert_eq!(keyword_values::<T>(), all);
        let error = "bogus".parse::<T>().unwrap_err();
        let listed: Vec<&str> = error
            .strip_prefix("expected ")
            .unwrap()
            .split([',', ' '])
            .filter(|word| !word.is_empty() && *word != "or")
            .collect();
        assert_eq!(listed, T::KEYWORDS, "{error}");
        assert!("".parse::<T>().is_err());
        assert!(all[0].to_string().to_uppercase().parse::<T>().is_err());
    }

    fn keyword_values<T: Keywords>() -> Vec<T> {
        T::KEYWORDS
            .iter()
            .map(|keyword| keyword.parse().unwrap())
            .collect()
    }

    #[test]
    fn keyword_values_round_trip_and_errors_list_them() {
        check_keywords(Transport::ALL);
        check_keywords(DynamicResolution::ALL);
        check_keywords(ColorCorrection::ALL);
        check_keywords(Preference::ALL);
        check_keywords(Theme::ALL);
        check_keywords(LogLevel::ALL);
        check_keywords(Fit::ALL);
        check_keywords(ChartRenderer::ALL);
        check_keywords(Workload::ALL);
        check_keywords(BenchRenderer::ALL);
    }

    #[test]
    fn verbosity_raises_the_log_level() {
        assert_eq!(LogLevel::from_verbosity(0), None);
        assert_eq!(LogLevel::from_verbosity(1), Some(LogLevel::Info));
        assert_eq!(LogLevel::from_verbosity(2), Some(LogLevel::Debug));
        assert_eq!(LogLevel::from_verbosity(3), Some(LogLevel::Trace));
        assert_eq!(LogLevel::from_verbosity(9), Some(LogLevel::Trace));
    }

    #[test]
    fn waits() {
        assert_eq!("load".parse(), Ok(Wait::Load));
        assert_eq!("idle".parse(), Ok(Wait::Idle));
        assert_eq!("0".parse(), Ok(Wait::Delay(Duration::ZERO)));
        assert_eq!("2".parse(), Ok(Wait::Delay(Duration::from_secs(2))));
        assert_eq!("1.5".parse(), Ok(Wait::Delay(Duration::from_millis(1500))));
        assert_eq!(".5".parse(), Ok(Wait::Delay(Duration::from_millis(500))));
        assert_eq!(
            "#chart canvas".parse(),
            Ok(Wait::Selector("#chart canvas".into()))
        );
        assert_eq!(".ready".parse(), Ok(Wait::Selector(".ready".into())));
        for invalid in [
            "",
            "  ",
            "500ms",
            "1.5s",
            "-1",
            "+5x",
            "1e400",
            "99999999999",
        ] {
            assert!(invalid.parse::<Wait>().is_err(), "{invalid:?}");
        }
        // Selectors starting with characters that can also begin a number.
        for selector in ["-moz-thing", ".item"] {
            assert_eq!(selector.parse(), Ok(Wait::Selector(selector.into())));
        }
        for wait in ["load", "idle", "2", "0.25", "main > .chart"] {
            assert_eq!(wait.parse::<Wait>().unwrap().to_string(), wait);
        }
        assert_eq!(keyword_values::<Wait>(), [Wait::Load, Wait::Idle]);
    }

    #[test]
    fn css_sizes() {
        let size: CssSize = "1280x800".parse().unwrap();
        assert_eq!((size.width.get(), size.height.get()), (1280, 800));
        assert_eq!(size.to_string(), "1280x800");
        for invalid in [
            "", "1280", "1280x", "x800", "0x800", "1280x0", "1280X800", "1x2x3", "65536x1",
        ] {
            assert!(invalid.parse::<CssSize>().is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn max_fps() {
        let fps = |n| MaxFps(NonZeroU16::new(n).unwrap());
        assert_eq!("1".parse(), Ok(fps(1)));
        assert_eq!("60".parse(), Ok(fps(60)));
        assert_eq!("1000".parse(), Ok(fps(1000)));
        assert_eq!(fps(60).to_string(), "60");
        for invalid in ["", "0", "1001", "59.94", "-1", "sixty"] {
            assert!(invalid.parse::<MaxFps>().is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn bounded_numbers() {
        assert_eq!("0.35".parse(), Ok(MinScale(0.35)));
        assert_eq!("1".parse(), Ok(MinScale(1.0)));
        assert_eq!("2".parse(), Ok(DevicePixelRatio(2.0)));
        assert_eq!("0.3".parse(), Ok(Zoom(0.3)));
        assert_eq!("5".parse(), Ok(Zoom(5.0)));
        for invalid in ["", "0", "-0", "-0.5", "1.01", "NaN", "inf", "half"] {
            assert!(invalid.parse::<MinScale>().is_err(), "{invalid:?}");
        }
        for invalid in ["0", "-1", "8.5", "NaN", "inf"] {
            assert!(invalid.parse::<DevicePixelRatio>().is_err(), "{invalid:?}");
        }
        for invalid in ["0", "0.29", "5.01", "NaN"] {
            assert!(invalid.parse::<Zoom>().is_err(), "{invalid:?}");
        }
        assert_eq!(MinScale(0.35).to_string(), "0.35");
        assert_eq!(DevicePixelRatio(1.5).to_string(), "1.5");
        assert_eq!(Zoom(2.0).to_string(), "2");
    }

    #[test]
    fn seconds() {
        assert_eq!("2.5".parse(), Ok(Seconds(Duration::from_millis(2500))));
        assert_eq!("10".parse::<Seconds>().unwrap().to_string(), "10");
        assert_eq!("86400".parse(), Ok(Seconds(Duration::from_hours(24))));
        for invalid in ["", "0", "-1", "NaN", "inf", "1e300", "86401", "two"] {
            assert!(invalid.parse::<Seconds>().is_err(), "{invalid:?}");
        }
    }
}
