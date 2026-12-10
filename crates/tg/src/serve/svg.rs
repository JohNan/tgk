//! Intrinsic sizing and HTML wrapping for live SVG views in `tg serve`.
//!
//! SVGs are laid out like images: sized to their root element's intrinsic CSS dimensions scaled by
//! the display's pixel ratio, shrunk to fit the requested cell bounds, and never enlarged.

use std::fmt::Write as _;
use std::path::Path;

use tgk::{CellSize, GridSize, PixelSize};

use super::colors::Colors;
use super::view::{PictureLayout, picture_layout, theme_style};

// CSS default object size when an SVG omits intrinsic dimensions.
const DEFAULT_SIZE: SvgSize = SvgSize {
    width: 300.0,
    height: 150.0,
};

const SHORTEST_SIDE: f64 = 0.01;
const LONGEST_SIDE: f64 = 100_000.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SvgSize {
    pub(crate) width: f64,
    pub(crate) height: f64,
}

impl SvgSize {
    /// Extracts intrinsic CSS dimensions from the root `<svg>` tag (`width`, `height`, `viewBox`,
    /// falling back to CSS's 300×150 default).
    pub(crate) fn of(markup: &str) -> Self {
        let attributes = root_tag(markup).map_or("", |root| root.attributes);
        let length = |name| attribute(attributes, name).and_then(length);
        let width = length("width");
        let height = length("height");
        let view_box = attribute(attributes, "viewBox").and_then(view_box);
        let (width, height) = match (width, height, view_box) {
            (Some(width), Some(height), _) => (width, height),
            (Some(width), None, Some(view_box)) => {
                (width, width * view_box.height / view_box.width)
            }
            (None, Some(height), Some(view_box)) => {
                (height * view_box.width / view_box.height, height)
            }
            (None, None, Some(view_box)) => (view_box.width, view_box.height),
            (width, height, None) => (
                width.unwrap_or(DEFAULT_SIZE.width),
                height.unwrap_or(DEFAULT_SIZE.height),
            ),
        };
        let side = |css: f64| css.clamp(SHORTEST_SIDE, LONGEST_SIDE);
        Self {
            width: side(width),
            height: side(height),
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to u32 range"
    )]
    pub(crate) fn device_pixels(self, ratio: f32) -> PixelSize {
        let side = |css: f64| {
            (css * f64::from(ratio))
                .round()
                .clamp(1.0, f64::from(u32::MAX)) as u32
        };
        PixelSize::new(side(self.width), side(self.height))
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "bounded by LONGEST_SIDE"
    )]
    pub(crate) fn reported(self, layout: &PictureLayout, ratio: f32) -> (PixelSize, PixelSize) {
        let whole = |css: f64| css.round().max(1.0) as u32;
        let natural = PixelSize::new(whole(self.width), whole(self.height));
        if !layout.shrunk {
            return (natural, natural);
        }
        let css = |pixels: u32| whole(f64::from(pixels) / f64::from(ratio));
        (
            natural,
            PixelSize::new(css(layout.size.width), css(layout.size.height)),
        )
    }
}

pub(crate) fn layout(size: SvgSize, asked: GridSize, cell: CellSize, ratio: f32) -> PictureLayout {
    picture_layout(size.device_pixels(ratio), asked, cell)
}

pub(crate) fn is_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("svg"))
}

pub(crate) fn markup(bytes: Vec<u8>) -> String {
    let mut markup = String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
    if markup.starts_with('\u{feff}') {
        markup.drain(..'\u{feff}'.len_utf8());
    }
    markup
}

/// Wraps `markup` in an HTML document that renders the root `<svg>` at its intrinsic size
/// (shrunk to fit if needed, never enlarged) with terminal theme defaults.
///
/// Content before `<svg>` (XML declarations, DOCTYPE internal subsets) is stripped so HTML parsing
/// does not render it as stray text.
pub(crate) fn document(markup: &str, size: SvgSize, colors: &Colors) -> String {
    let SvgSize { width, height } = size;
    let (wide, tall) = (width / height, height / width);
    let head = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">{theme}<style>html, body {{ \
         margin: 0; overflow: hidden; }} body > svg:first-of-type {{ display: block !important; \
         margin: 0 !important; width: min({width}px, 100vw, calc(100vh * {wide})) !important; \
         height: min({height}px, 100vh, calc(100vw * {tall})) !important; min-width: 0 \
         !important; min-height: 0 !important; max-width: none !important; max-height: none \
         !important; }}</style></head><body>",
        theme = theme_style(colors),
    );
    let end = "</body></html>";
    let mut document = String::with_capacity(head.len() + markup.len() + end.len() + 64);
    document.push_str(&head);
    match root_tag(markup) {
        Some(root) => {
            document.push_str(&markup[root.start..root.name_end]);
            // Synthesize a viewBox when missing so scaling shrinks instead of cropping.
            if attribute(root.attributes, "viewBox").is_none() {
                let _ = write!(document, " viewBox=\"0 0 {width} {height}\"");
            }
            document.push_str(&markup[root.name_end..]);
        }
        None => document.push_str(markup),
    }
    document.push_str(end);
    document
}

struct RootTag<'a> {
    start: usize,
    name_end: usize,
    attributes: &'a str,
}

fn root_tag(markup: &str) -> Option<RootTag<'_>> {
    let mut at = 0;
    loop {
        at += markup[at..].find('<')?;
        let rest = &markup[at..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            at += "<!--".len() + comment.find("-->")? + "-->".len();
        } else if let Some(instruction) = rest.strip_prefix("<?") {
            at += "<?".len() + instruction.find("?>")? + "?>".len();
        } else if rest.starts_with("<!") {
            at += declaration_end(rest)?;
        } else {
            let tag = &rest[1..];
            let name = tag
                .find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
                .unwrap_or(tag.len());
            if tag[..name].eq_ignore_ascii_case("svg") {
                let attributes = &tag[name..];
                return Some(RootTag {
                    start: at,
                    name_end: at + 1 + name,
                    attributes: &attributes[..tag_end(attributes)],
                });
            }
            at += 1;
        }
    }
}

fn declaration_end(text: &str) -> Option<usize> {
    let mut depth = 0_u32;
    for (at, c) in text.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            '>' if depth == 0 => return Some(at + 1),
            _ => {}
        }
    }
    None
}

fn tag_end(text: &str) -> usize {
    let mut quote = None;
    for (at, c) in text.char_indices() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(open), _) if c == open => quote = None,
            (None, '>') => return at,
            _ => {}
        }
    }
    text.len()
}

fn attribute<'a>(attributes: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = attributes;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '/');
        if rest.is_empty() {
            return None;
        }
        let key_end = rest
            .find(|c: char| c.is_ascii_whitespace() || c == '=' || c == '/')
            .unwrap_or(rest.len());
        let (key, after) = rest.split_at(key_end);
        let after = after.trim_start_matches(|c: char| c.is_ascii_whitespace());
        let (value, next) = match after.strip_prefix('=') {
            None => ("", after),
            Some(value) => {
                let value = value.trim_start_matches(|c: char| c.is_ascii_whitespace());
                match value.chars().next() {
                    Some(quote @ ('"' | '\'')) => {
                        let inner = &value[1..];
                        let end = inner.find(quote).unwrap_or(inner.len());
                        (&inner[..end], inner.get(end + 1..).unwrap_or_default())
                    }
                    _ => value.split_at(
                        value
                            .find(|c: char| c.is_ascii_whitespace())
                            .unwrap_or(value.len()),
                    ),
                }
            }
        };
        if key.eq_ignore_ascii_case(name) {
            return Some(value);
        }
        rest = next;
    }
}

fn length(value: &str) -> Option<f64> {
    let (number, unit) = number(value.trim())?;
    let pixels = match unit.to_ascii_lowercase().as_str() {
        "" | "px" => 1.0,
        "in" => 96.0,
        "cm" => 96.0 / 2.54,
        "mm" => 96.0 / 25.4,
        "q" => 96.0 / 101.6,
        "pt" => 96.0 / 72.0,
        "pc" | "em" | "rem" => 16.0,
        "ex" => 8.0,
        _ => return None,
    };
    let length = number * pixels;
    (length.is_finite() && length > 0.0).then_some(length)
}

fn number(text: &str) -> Option<(f64, &str)> {
    let bytes = text.as_bytes();
    let digits = |from: usize| {
        bytes.get(from..).map_or(0, |rest| {
            rest.iter().take_while(|byte| byte.is_ascii_digit()).count()
        })
    };
    let mut end = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let whole = digits(end);
    end += whole;
    let mut fraction = 0;
    if bytes.get(end) == Some(&b'.') {
        fraction = digits(end + 1);
        end += 1 + fraction;
    }
    if whole + fraction == 0 {
        return None;
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
        let exponent = digits(end + 1 + sign);
        if exponent > 0 {
            end += 1 + sign + exponent;
        }
    }
    Some((text[..end].parse().ok()?, &text[end..]))
}

fn view_box(value: &str) -> Option<SvgSize> {
    let numbers = value
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|part| !part.is_empty())
        .map(str::parse::<f64>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let &[_, _, width, height] = numbers.as_slice() else {
        return None;
    };
    (width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0)
        .then_some(SvgSize { width, height })
}

#[cfg(test)]
mod tests {
    use tgk::{ColorScheme, Rgba8};

    use super::*;

    fn size(markup: &str) -> (f64, f64) {
        let size = SvgSize::of(markup);
        (size.width, size.height)
    }

    #[test]
    fn the_root_element_gives_the_size_in_css_pixels() {
        assert_eq!(
            size(r#"<svg width="400" height="200"></svg>"#),
            (400.0, 200.0)
        );
        assert_eq!(size("<svg height='2in' width='1.5in'/>"), (144.0, 192.0));
        assert_eq!(size("<SVG WIDTH=80px HEIGHT=6em>"), (80.0, 96.0));
        assert_eq!(size(r#"<svg width="72pt" height="1e2">"#), (96.0, 100.0));
        let (width, height) = size(r#"<svg width="2.54cm" height="25.4mm">"#);
        assert!((width - 96.0).abs() < 1e-9 && (height - 96.0).abs() < 1e-9);
        assert_eq!(
            size(r#"<svg width="10" height="20"><rect width="99"/></svg>"#),
            (10.0, 20.0)
        );
    }

    #[test]
    fn a_view_box_gives_the_size_or_the_shape() {
        assert_eq!(size(r#"<svg viewBox="0 0 800 400">"#), (800.0, 400.0));
        assert_eq!(size(r#"<svg viewbox="-10,-10, 120,60">"#), (120.0, 60.0));
        assert_eq!(
            size(r#"<svg width="200" viewBox="0 0 800 400">"#),
            (200.0, 100.0)
        );
        assert_eq!(
            size(r#"<svg height="300" viewBox="0 0 800 400">"#),
            (600.0, 300.0)
        );
        assert_eq!(
            size(r#"<svg width="100%" height="100%" viewBox="0 0 64 32">"#),
            (64.0, 32.0)
        );
        assert_eq!(
            size(r#"<svg width="10" height="10" viewBox="0 0 800 400">"#),
            (10.0, 10.0)
        );
    }

    #[test]
    fn a_side_given_nowhere_is_as_a_browser_takes_it() {
        assert_eq!(
            size(r#"<svg xmlns="http://www.w3.org/2000/svg">"#),
            (300.0, 150.0)
        );
        assert_eq!(size(r#"<svg width="40">"#), (40.0, 150.0));
        assert_eq!(
            size(r#"<svg width="auto" height="-5" viewBox="0 0 0 10">"#),
            (300.0, 150.0)
        );
        assert_eq!(size("not svg at all"), (300.0, 150.0));
        assert_eq!(
            size(r#"<svg width="1e300" height="1">"#),
            (LONGEST_SIDE, 1.0)
        );
        assert_eq!(
            size(r#"<svg width="1e-300" viewBox="0 0 1e300 1">"#),
            (SHORTEST_SIDE, SHORTEST_SIDE)
        );
    }

    #[test]
    fn what_comes_before_the_root_element_is_passed_over() {
        let markup = concat!(
            "\u{feff}<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<!-- <svg width=\"1\" height=\"1\"> in a comment -->\n",
            "<!DOCTYPE svg PUBLIC \"-//W3C//DTD SVG 1.1//EN\" [ <!ENTITY e \"<svg>\"> ]>\n",
            "<svg xmlns=\"http://www.w3.org/2000/svg\" data-note='a > b' width=\"64\"\n",
            "     height=\"48\">"
        );
        assert_eq!(size(markup), (64.0, 48.0));
        assert_eq!(
            size(r#"<svgx width="1"><svg width="5" height="6">"#),
            (5.0, 6.0)
        );
    }

    #[test]
    fn numbers_and_units_are_read_as_css_reads_them() {
        assert_eq!(number("12.5px"), Some((12.5, "px")));
        assert_eq!(number("-.5e1em"), Some((-5.0, "em")));
        assert_eq!(number("3em"), Some((3.0, "em")));
        assert_eq!(number("px"), None);
        assert_eq!(length("10%"), None);
        assert_eq!(length("10 px"), None);
        assert_eq!(length("0"), None);
        assert_eq!(length("1Q"), Some(96.0 / 101.6));
    }

    #[test]
    fn it_is_laid_out_as_a_picture_of_its_device_pixels() {
        let cell = CellSize::new(16, 34);
        let size = SvgSize::of(r#"<svg width="400" height="200">"#);
        let fits = layout(size, GridSize::new(100, 30), cell, 2.0);
        assert_eq!(fits.size, PixelSize::new(800, 400));
        assert_eq!(fits.cells, GridSize::new(50, 12));
        assert!(!fits.shrunk);
        let reported = size.reported(&fits, 2.0);
        assert_eq!(
            reported,
            (PixelSize::new(400, 200), PixelSize::new(400, 200))
        );
        let shrunk = layout(size, GridSize::new(25, 30), cell, 2.0);
        assert_eq!(shrunk.size, PixelSize::new(400, 200));
        assert!(shrunk.shrunk);
        assert_eq!(size.reported(&shrunk, 2.0).1, PixelSize::new(200, 100));
        assert_eq!(
            layout(size, GridSize::new(100, 30), CellSize::new(8, 17), 1.0).cells,
            GridSize::new(50, 12)
        );
        let odd = SvgSize::of(r#"<svg width="10.25" height="10">"#);
        let (natural, shown) = odd.reported(&layout(odd, GridSize::new(9, 9), cell, 2.0), 2.0);
        assert_eq!(natural, shown);
    }

    #[test]
    fn its_document_sizes_the_root_element_in_the_terminals_colors() {
        let colors = Colors {
            scheme: ColorScheme::Dark,
            background: Rgba8::opaque(0x28, 0x2c, 0x34),
            foreground: Rgba8::WHITE,
            source: super::super::colors::Source::Guess,
            follows_appearance: false,
        };
        let size = SvgSize::of(r#"<svg viewBox="0 0 400 200">"#);
        let document = document(r#"<svg viewBox="0 0 400 200"></svg>"#, size, &colors);
        let head = "<!doctype html><html><head><meta charset=\"utf-8\"><style>:where(:root) { \
                    --tgk-background: #282c34;";
        assert!(document.starts_with(head), "{document}");
        assert!(document.contains("width: min(400px, 100vw, calc(100vh * 2)) !important"));
        assert!(document.contains("height: min(200px, 100vh, calc(100vw * 0.5)) !important"));
        assert!(document.ends_with("<body><svg viewBox=\"0 0 400 200\"></svg></body></html>"));
    }

    #[test]
    fn its_document_holds_the_root_element_on_and_shrinks_what_has_no_view_box() {
        let colors = Colors {
            scheme: ColorScheme::Light,
            background: Rgba8::WHITE,
            foreground: Rgba8::opaque(0, 0, 0),
            source: super::super::colors::Source::Guess,
            follows_appearance: false,
        };
        let body = |markup: &str| {
            let document = document(markup, SvgSize::of(markup), &colors);
            let at = document.find("<body>").expect("body tag") + "<body>".len();
            document[at..].to_owned()
        };
        let exported = concat!(
            "<?xml version=\"1.0\"?>\n<!DOCTYPE svg [ <!ENTITY ns \"http://ns\"> ]>\n",
            "<!-- made by a program -->\n<svg viewBox=\"0 0 8 4\"><rect/></svg>"
        );
        assert_eq!(
            body(exported),
            "<svg viewBox=\"0 0 8 4\"><rect/></svg></body></html>"
        );
        assert_eq!(
            body("<svg width=\"10cm\" height=\"20\"><rect/></svg>"),
            "<svg viewBox=\"0 0 377.95275590551176 20\" width=\"10cm\" height=\"20\"><rect/></svg>\
             </body></html>"
        );
        assert_eq!(
            body("<svg/>"),
            "<svg viewBox=\"0 0 300 150\"/></body></html>"
        );
        assert_eq!(body("no svg"), "no svg</body></html>");
    }

    #[test]
    fn svg_files_are_told_by_their_extension_and_read_as_text() {
        assert!(is_file(Path::new("a/flow.svg")) && is_file(Path::new("FLOW.SVG")));
        assert!(!is_file(Path::new("flow.svgz")) && !is_file(Path::new("svg")));
        assert_eq!(markup(b"\xef\xbb\xbf<svg/>".to_vec()), "<svg/>");
        assert_eq!(markup(b"<svg>\xff</svg>".to_vec()), "<svg>\u{fffd}</svg>");
    }
}
