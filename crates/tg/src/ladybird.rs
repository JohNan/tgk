//! Shared Ladybird helpers: URL resolution, viewport sizing, page capture (online and offline),
//! HTML script inlining, and PNG output.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::num::NonZeroU16;
use std::path::Path;
use std::time::Instant;

use tgk::json::Json;
use tgk::ladybird::{
    Capture, CaptureOptions, LadybirdError, LadybirdOptions, LadybirdRenderer, Wait,
};
use tgk::{
    Activity, App, AppError, ColorScheme, Event, EventSink, FrameHandle, FrameView, GridSize,
    PixelSize, Renderer, RendererEvent, RendererId, Rgba8, Step, SurfaceId, Viewport,
};

use crate::cli::GlobalOptions;
use crate::cli::value::{CssSize, DevicePixelRatio};
use crate::{Error, session};

const SCHEMES: [&str; 5] = ["http", "https", "file", "data", "about"];
const PAGE_EXTENSIONS: [&str; 4] = ["html", "htm", "xhtml", "svg"];
const PAGE_FILE_SIZE: CssSize = CssSize::new(1280, 800);

// Extensions treated as local filenames rather than hostnames when resolving addresses.
const IMAGE_EXTENSIONS: [&str; 26] = [
    "png", "apng", "jpg", "jpeg", "jfif", "gif", "webp", "avif", "heic", "heif", "bmp", "ico",
    "cur", "tif", "tiff", "jxl", "qoi", "tga", "tvg", "dds", "pbm", "pgm", "ppm", "pnm", "pam",
    "svgz",
];

fn is_one_of(word: &str, known: &[&str]) -> bool {
    known.iter().any(|known| word.eq_ignore_ascii_case(known))
}

pub(crate) fn is_page(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|extension| is_one_of(extension, &PAGE_EXTENSIONS))
}

/// Resolves user input into a URL or `file://` URL for an existing local path.
pub(crate) fn address(text: &str) -> Option<String> {
    let text = text.trim();
    url(text).or_else(|| {
        Path::new(text)
            .canonicalize()
            .ok()
            .map(|path| file_url(&path))
    })
}

/// Parses `text` as a URL or bare hostname, returning `None` if an existing file has that name.
pub(crate) fn url(text: &str) -> Option<String> {
    let url = match text.split_once(':') {
        Some((scheme, _)) if is_one_of(scheme, &SCHEMES) => text.to_owned(),
        _ => site(text)?,
    };
    // Check filesystem last so non-URLs fail fast without a stat call.
    (!Path::new(text).exists()).then_some(url)
}

// Recognizes bare hostnames like `example.com` or `localhost:8080`, rejecting filenames with
// page/image extensions (`photo.png`, `page.html`, `shots.2024/photo.jpg`).
fn site(text: &str) -> Option<String> {
    let host = text.split(['/', '?', '#']).next().unwrap_or_default();
    let name = host.rsplit_once(':').map_or(host, |(name, port)| {
        if port.bytes().all(|byte| byte.is_ascii_digit()) {
            name
        } else {
            host
        }
    });
    let number = |label: &str| label.bytes().all(|byte| byte.is_ascii_digit());
    let ipv4 = name.split('.').count() == 4 && name.split('.').all(number);
    let local = name.eq_ignore_ascii_case("localhost")
        || name == "[::1]"
        || (ipv4 && name.starts_with("127."));
    let last = name.rsplit('.').next().unwrap_or_default();
    let domain =
        !number(last) && !is_one_of(last, &PAGE_EXTENSIONS) && !is_one_of(last, &IMAGE_EXTENSIONS);
    let plausible = !name.split('.').any(str::is_empty)
        && (local || (name.contains('.') && (domain || ipv4)))
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-.[]:".contains(&byte))
        && !text.contains(char::is_whitespace);
    plausible.then(|| {
        let scheme = if local { "http" } else { "https" };
        format!("{scheme}://{text}")
    })
}

pub(crate) fn file_url(path: &Path) -> String {
    let mut url = String::from("file://");
    for &byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            url.push(char::from(byte));
        } else {
            let _ = write!(url, "%{byte:02X}");
        }
    }
    url
}

pub(crate) fn options(global: &GlobalOptions) -> LadybirdOptions {
    LadybirdOptions::new()
        .log(global.log_file.clone())
        .hide_scrollbars(true)
}

pub(crate) fn css_size(css: CssSize, ratio: f32) -> PixelSize {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "max 65535 * 8 fits well within u32"
    )]
    let scaled = |side: NonZeroU16| ((f32::from(side.get()) * ratio).round() as u32).max(1);
    PixelSize::new(scaled(css.width), scaled(css.height))
}

pub(crate) fn file_viewport(global: &GlobalOptions, css: CssSize) -> Viewport {
    let ratio = global.scale.map_or(1.0, DevicePixelRatio::get);
    let scheme = session::color_scheme(global.theme).unwrap_or(ColorScheme::Light);
    Viewport::new(css_size(css, ratio))
        .with_device_pixel_ratio(ratio)
        .with_colors(scheme, Rgba8::WHITE)
}

pub(crate) fn page_viewport(
    app: &App,
    css: Option<CssSize>,
    area: Option<GridSize>,
) -> Result<Viewport, Error> {
    let size = if let Some(css) = css {
        css_size(css, app.device_pixel_ratio())
    } else {
        let cell = app.cell_size().ok_or(Error::App(AppError::NoCellSize))?;
        app.inline_area(area).to_pixels(cell)
    };
    Ok(app.viewport(size))
}

pub(crate) fn surface_viewport(app: &App, id: SurfaceId) -> Viewport {
    app.viewport(app.surface_size(id).unwrap_or_default())
}

pub(crate) fn failed(event: RendererEvent) -> Result<(), Error> {
    match event {
        RendererEvent::Error(error) => Err(Error::App(AppError::Renderer(error))),
        RendererEvent::Closed => Err(Error::Ladybird(LadybirdError::Stopped)),
        _ => Ok(()),
    }
}

pub(crate) fn write_png(path: &Path, frame: FrameView<'_>) -> Result<(), Error> {
    std::fs::write(path, tgk::png::encode(frame)).map_err(|source| Error::OutputFile {
        path: path.to_owned(),
        source,
    })
}

pub(crate) fn start(global: &GlobalOptions) -> Result<LadybirdRenderer, Error> {
    LadybirdRenderer::new(&options(global)).map_err(Error::Ladybird)
}

pub(crate) fn start_interactive(global: &GlobalOptions) -> Result<LadybirdRenderer, Error> {
    LadybirdRenderer::new(&options(global).hide_scrollbars(false)).map_err(Error::Ladybird)
}

/// Builds a self-contained HTML document by inlining `scripts` and optionally injecting a root
/// background color.
///
/// Setting `:root { background: ... }` at the top of `<head>` prevents Ladybird from flashing its
/// default white or dark-gray canvas on the first frame before scripts apply theme colors.
pub(crate) fn document(page: &str, scripts: &[(&str, &str)], background: Option<Rgba8>) -> String {
    let mut page = match background {
        Some(background) => page.replacen(
            "<head>",
            &format!("<head>\n<style>:root {{ background: {background}; }}</style>"),
            1,
        ),
        None => page.to_owned(),
    };
    for (name, script) in scripts {
        page = page.replace(
            &format!("<script src=\"{name}\"></script>"),
            &format!("<script>\n{script}\n</script>"),
        );
    }
    page
}

pub(crate) fn rendered_capture(spec: &Json) -> CaptureOptions {
    CaptureOptions::new(Wait::Rendered)
        .script(Some(format!("tgk._receive({spec});")))
        .fail_on_errors(true)
}

/// Returns the host set in `TGK_LADYBIRD_HOST`, or `None` to skip when unset or empty.
///
/// Panics if the variable points to a missing file.
#[cfg(test)]
pub(crate) fn development_host() -> Option<std::path::PathBuf> {
    let Some(host) = std::env::var_os("TGK_LADYBIRD_HOST").filter(|host| !host.is_empty()) else {
        eprintln!("skipped: TGK_LADYBIRD_HOST is not set");
        return None;
    };
    let location = tgk::ladybird::locate(Some(Path::new(&host))).expect("a Ladybird host");
    Some(location.path)
}

#[cfg(test)]
pub(crate) fn start_page(
    host: &Path,
    html: &str,
    viewport: Viewport,
) -> (LadybirdRenderer, std::sync::mpsc::Receiver<RendererEvent>) {
    let options = LadybirdOptions::new()
        .host(Some(host.to_owned()))
        .hide_scrollbars(true);
    let mut renderer = LadybirdRenderer::new(&options).expect("host should start");
    renderer.page().load_html(html).expect("page should load");
    let (sink, events) = EventSink::channel(4096);
    renderer
        .start(viewport, sink)
        .expect("renderer should start");
    (renderer, events)
}

#[cfg(test)]
pub(crate) fn assert_painted_on(page: &str, background: Rgba8) {
    let style = format!("<head>\n<style>:root {{ background: {background}; }}</style>");
    assert_eq!(page.matches(&style).count(), 1, "{page:.300}");
    assert_eq!(page.matches("<head>").count(), 1, "{page:.300}");
}

#[cfg(test)]
pub(crate) fn assert_holds_scripts(page: &str, scripts: &[(&str, &str)]) {
    assert!(!page.contains("<script src="), "{page:.300}");
    for (name, script) in scripts {
        // An embedded `</script` sequence would prematurely terminate the script tag.
        assert!(
            !script.to_ascii_lowercase().contains("</script"),
            "{name} contains a closing script tag"
        );
        assert!(page.contains(script), "{name} is missing from page");
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Content<'a> {
    Url(&'a str),
    Html(&'a str),
}

fn load(renderer: &LadybirdRenderer, content: Content<'_>) -> Result<(), Error> {
    let page = renderer.page();
    match content {
        Content::Url(url) => page.navigate(url),
        Content::Html(html) => page.load_html(html),
    }
    .map_err(Error::Ladybird)
}

/// Reusable Ladybird renderer for sequential page captures in a terminal session.
pub(crate) struct Pages {
    renderer: LadybirdRenderer,
    id: Option<RendererId>,
}

impl Pages {
    pub(crate) fn new(global: &GlobalOptions) -> Result<Self, Error> {
        Ok(Self {
            renderer: start(global)?,
            id: None,
        })
    }

    /// Captures `content` while continuing to process terminal events. Hides the view afterward so
    /// it stops producing unused frames between captures.
    pub(crate) fn capture(
        &mut self,
        app: &mut App,
        content: Content<'_>,
        viewport: Viewport,
        options: CaptureOptions,
    ) -> Result<FrameHandle, Error> {
        let renderer_error = |error| Error::App(AppError::Renderer(error));
        let id = if let Some(id) = self.id {
            self.renderer
                .set_activity(Activity::Focused)
                .map_err(renderer_error)?;
            self.renderer
                .set_viewport(viewport)
                .map_err(renderer_error)?;
            load(&self.renderer, content)?;
            id
        } else {
            // Queued before the view exists; loads as soon as `start` creates it.
            load(&self.renderer, content)?;
            let (id, sink) = app.renderer_sink();
            self.renderer
                .start(viewport, sink)
                .map_err(renderer_error)?;
            *self.id.insert(id)
        };
        let picture = self.run(app, id, viewport, options);
        let hidden = self
            .renderer
            .set_activity(Activity::Hidden)
            .map_err(renderer_error);
        picture.and_then(|picture| hidden.map(|()| picture))
    }

    fn run(
        &mut self,
        app: &mut App,
        id: RendererId,
        viewport: Viewport,
        options: CaptureOptions,
    ) -> Result<FrameHandle, Error> {
        let mut capture = Capture::new(options, viewport, Instant::now());
        loop {
            let picture = match app.next(Some(capture.deadline())).map_err(Error::App)? {
                Step::Event(Event::Renderer(from, event)) if from == id => {
                    capture.handle(event, &mut self.renderer, Instant::now())
                }
                Step::Timeout => capture.on_deadline(&mut self.renderer, Instant::now()),
                Step::Exit(exit) => return Err(Error::App(AppError::Interrupted(exit))),
                _ => continue,
            }
            .map_err(Error::Capture)?;
            if let Some(picture) = picture {
                return Ok(picture);
            }
        }
    }
}

/// Captures a page headlessly without opening a terminal (used by `--output`).
pub(crate) fn capture_offline(
    mut renderer: LadybirdRenderer,
    content: Content<'_>,
    viewport: Viewport,
    options: CaptureOptions,
) -> Result<FrameHandle, Error> {
    load(&renderer, content)?;
    let (sink, events) = EventSink::channel(64);
    renderer
        .start(viewport, sink)
        .map_err(|error| Error::App(AppError::Renderer(error)))?;
    Capture::new(options, viewport, Instant::now())
        .run(&mut renderer, &events)
        .map_err(Error::Capture)
}

pub(crate) fn write_page(
    global: &GlobalOptions,
    url: &str,
    css: Option<CssSize>,
    zoom: Option<f64>,
    options: CaptureOptions,
    output: &Path,
) -> Result<(), Error> {
    let renderer = start(global)?;
    if let Some(zoom) = zoom {
        renderer.page().set_zoom(zoom).map_err(Error::Ladybird)?;
    }
    let viewport = file_viewport(global, css.unwrap_or(PAGE_FILE_SIZE));
    let picture = capture_offline(renderer, Content::Url(url), viewport, options)?;
    write_png(output, picture.view())
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Duration;

    use super::*;
    use crate::pages::DemoPage;

    #[test]
    fn documents_hold_their_scripts_and_start_on_their_background() {
        let page = "<!doctype html><html><head><title>t</title><script src=\"a.js\"></script>\
                    </head><body></body></html>";
        let scripts = [("a.js", "go();")];
        assert_eq!(
            document(page, &scripts, None),
            "<!doctype html><html><head><title>t</title><script>\ngo();\n</script>\
             </head><body></body></html>"
        );
        let background = Rgba8::new(0x28, 0x2c, 0x34, 0xff);
        let painted = document(page, &scripts, Some(background));
        assert_eq!(
            painted,
            "<!doctype html><html><head>\n<style>:root { background: #282c34; }</style>\
             <title>t</title><script>\ngo();\n</script></head><body></body></html>"
        );
        assert_painted_on(&painted, background);
    }

    // Verify every generated page paints its intended background from frame 1 (even when reusing
    // a view across pages), never flashing Ladybird's default white or dark gray.
    #[test]
    fn generated_pages_show_their_background_from_their_first_frame() {
        let Some(host) = development_host() else {
            return;
        };
        let background = Rgba8::new(0x28, 0x2c, 0x34, 0xff);
        // Dark-mode background used by the article and input tester pages.
        let own = Rgba8::new(0x1b, 0x1d, 0x23, 0xff);
        let pages = [
            (
                "examples",
                crate::examples::page(Some(background)),
                background,
                true,
            ),
            (
                "chart",
                crate::chart::page(Some(background)),
                background,
                true,
            ),
            (
                "walkthrough",
                DemoPage::Walkthrough.html(background),
                background,
                true,
            ),
            (
                "dashboard",
                DemoPage::Dashboard.html(background),
                background,
                false,
            ),
            ("article", DemoPage::Article.html(background), own, false),
            ("input tester", DemoPage::Input.html(background), own, false),
        ];
        let options = LadybirdOptions::new()
            .host(Some(host))
            .hide_scrollbars(true);
        let mut renderer = LadybirdRenderer::new(&options).expect("host should start");
        let page = renderer.page();
        let (sink, events) = EventSink::channel(4096);
        let size = PixelSize::new(480, 300);
        renderer
            .start(
                Viewport::new(size).with_colors(ColorScheme::Dark, background),
                sink,
            )
            .expect("renderer should start");
        let corners = [
            (0, 0),
            (size.width - 1, 0),
            (0, size.height - 1),
            (size.width - 1, size.height - 1),
        ];
        let mut shown = 0;
        // Allow in-flight frames from the previous page during navigation.
        let mut before = None;
        for (name, html, color, blank) in pages {
            let expected = [color.b, color.g, color.r, color.a];
            let either = |pixel: &[u8]| pixel == expected || before.is_some_and(|b| pixel == b);
            page.load_html(&html).expect("page should load");
            let mut deadline = Instant::now() + Duration::from_secs(20);
            let mut loaded = false;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match events.recv_timeout(left) {
                    Ok(RendererEvent::Frame(frame)) => {
                        shown += 1;
                        let view = frame.view();
                        if blank {
                            for y in 0..view.size().height {
                                for pixel in view.row(y).as_chunks::<4>().0 {
                                    assert!(either(pixel), "{name}, row {y}: {pixel:?}");
                                }
                            }
                        } else {
                            for (x, y) in corners {
                                let pixel = view.span(y, x, 1);
                                assert!(either(pixel), "{name} at {x}, {y}: {pixel:?}");
                            }
                        }
                    }
                    Ok(RendererEvent::Ready) if !loaded => {
                        loaded = true;
                        deadline = Instant::now() + Duration::from_millis(300);
                    }
                    Ok(_) => {}
                    Err(RecvTimeoutError::Timeout) if loaded => break,
                    Err(error) => panic!("{name} did not load: {error}"),
                }
            }
            before = Some(expected);
        }
        assert!(shown > 0, "expected at least one frame");
        renderer.stop().expect("host should stop");
    }

    #[test]
    fn css_pixels_scale_by_the_ratio() {
        let css = "1280x800".parse().unwrap();
        assert_eq!(css_size(css, 2.0), PixelSize::new(2560, 1600));
        assert_eq!(css_size(css, 1.5), PixelSize::new(1920, 1200));
    }

    #[test]
    fn addresses_are_urls_files_or_host_names() {
        assert_eq!(
            address("https://example.com/a b").as_deref(),
            Some("https://example.com/a b")
        );
        assert_eq!(address(" about:blank ").as_deref(), Some("about:blank"));
        assert_eq!(
            address("example.com/path?q=1").as_deref(),
            Some("https://example.com/path?q=1")
        );
        assert_eq!(
            address("en.wikipedia.org").as_deref(),
            Some("https://en.wikipedia.org")
        );
        assert_eq!(
            address("localhost:8080/app").as_deref(),
            Some("http://localhost:8080/app")
        );
        assert_eq!(address("127.0.0.1").as_deref(), Some("http://127.0.0.1"));
        assert_eq!(
            address("192.168.1.2:8000/").as_deref(),
            Some("https://192.168.1.2:8000/")
        );
        assert_eq!(
            address("example.com/photo.png").as_deref(),
            Some("https://example.com/photo.png")
        );
        let here = std::env::current_dir().unwrap();
        let manifest = here.join("Cargo.toml");
        assert_eq!(address("Cargo.toml"), Some(file_url(&manifest)));
        // Existing files take precedence over URL heuristics.
        assert_eq!(url("Cargo.toml"), None);
        for nonsense in [
            "",
            "two words",
            "no-dot",
            "ftp://example.com",
            "exa mple.com",
            "photo.png",
            "Photo.JPEG",
            "page.html",
            "notes:draft.html",
            "./photo.jpg",
            "../photo.jpg",
            "shots.2024/photo.jpg",
            "a..b.com",
            "127.0.0.1.png",
            "img.qoi",
        ] {
            assert_eq!(address(nonsense), None, "{nonsense:?}");
        }
    }

    #[test]
    fn file_urls_encode_what_paths_may_hold() {
        assert_eq!(
            file_url(Path::new("/tmp/a b/ch%rt é.html")),
            "file:///tmp/a%20b/ch%25rt%20%C3%A9.html"
        );
    }
}
