//! `tg chart`: renders Apache ECharts charts via Ladybird (static inline, live streaming,
//! fullscreen interactive, or PNG file output).
//!
//! ECharts, its word-cloud and liquid-fill custom series, and the template scripts are embedded
//! and inlined into a single HTML document so Ladybird loads them cleanly offline.

use std::fs;
use std::io::{BufRead, IsTerminal, Read};
use std::num::NonZeroU16;

use tgk::json::Json;
use tgk::ladybird::{BRIDGE, CaptureOptions, LadybirdRenderer, Page};
use tgk::log::Level;
use tgk::{
    App, AppError, ColorScheme, ConsoleLevel, DisplayMode, Event, Exit, Fit, GridSize, Keyboard,
    RendererEvent, Rgba8, Step, SurfaceOptions, Viewport,
};

use crate::Error;
use crate::cli::value::{ChartRenderer, CssSize};
use crate::cli::{Chart, ChartInput, GlobalOptions};
use crate::ladybird::{self, Pages};
use crate::session;

const PAGE: &str = include_str!("../../../assets/templates/chart.html");

pub(crate) const ECHARTS: &str = include_str!("../../../assets/echarts/echarts.min.js");

pub(crate) const WORD_CLOUD: (&str, &str) = (
    "word-cloud.auto.min.js",
    include_str!("../../../assets/echarts/custom-series/word-cloud/word-cloud.auto.min.js"),
);

pub(crate) const LIQUID_FILL: (&str, &str) = (
    "liquid-fill.auto.min.js",
    include_str!("../../../assets/echarts/custom-series/liquid-fill/liquid-fill.auto.min.js"),
);

pub(crate) const CHART_SCRIPTS: [(&str, &str); 5] = [
    ("bridge.js", BRIDGE),
    ("echarts.min.js", ECHARTS),
    WORD_CLOUD,
    LIQUID_FILL,
    (
        "charts.js",
        include_str!("../../../assets/templates/charts.js"),
    ),
];

const CHART: (&str, &str) = (
    "chart.js",
    include_str!("../../../assets/templates/chart.js"),
);

const DEFAULT_ROWS: u16 = 20;
const OUTPUT_SIZE: CssSize = CssSize::new(1280, 720);

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Drawing {
    pub(crate) scheme: ColorScheme,
    pub(crate) renderer: ChartRenderer,
    pub(crate) background: Option<Rgba8>,
    /// Disables animations and looping effects for static capture.
    pub(crate) still: bool,
}

impl Drawing {
    pub(crate) fn entries(self) -> Vec<(&'static str, Json)> {
        vec![
            ("theme", echarts_theme(self.scheme)),
            ("renderer", Json::from(self.renderer.to_string())),
            (
                "background",
                self.background
                    .map_or(Json::Null, |color| Json::from(color.to_string())),
            ),
            ("still", Json::Bool(self.still)),
        ]
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Chartable {
    Option(Json),
    /// ECharts-style JavaScript that assigns `option` (or calls `myChart.setOption`).
    Source(String),
}

pub(crate) fn run(chart: &Chart, global: &GlobalOptions) -> Result<(), Error> {
    if chart.output.is_some() {
        crate::output_takes_none(&[
            ("--rows", chart.rows.is_some()),
            ("--cols", chart.cols.is_some()),
            ("--live", chart.live),
            ("--interactive", chart.interactive),
            ("--placeholder", chart.placeholder),
        ])?;
    }
    if chart.interactive {
        crate::takes_none(
            "--interactive",
            "uses the full screen",
            &[
                ("--rows", chart.rows.is_some()),
                ("--cols", chart.cols.is_some()),
                ("--viewport", chart.viewport.is_some()),
                ("--placeholder", chart.placeholder),
            ],
        )?;
    }
    if chart.live {
        crate::takes_none(
            "--live",
            "sizes the chart to its terminal area",
            &[("--viewport", chart.viewport.is_some())],
        )?;
        if !matches!(chart.input, Some(ChartInput::File(_))) {
            return Err(Error::Usage(
                "--live reads updates from stdin, so pass the initial chart as a FILE",
            ));
        }
        if std::io::stdin().is_terminal() {
            return Err(Error::Usage("--live expects JSONL updates piped to stdin"));
        }
    }
    if chart.input.is_none() && std::io::stdin().is_terminal() {
        return Err(Error::Usage("pass a chart FILE, or pipe a chart to stdin"));
    }
    if let Some(output) = &chart.output {
        // Start Ladybird before reading input so startup overlaps with file I/O.
        let renderer = ladybird::start(global)?;
        let content = content(&read_input(chart)?)?;
        let viewport = ladybird::file_viewport(global, chart.viewport.unwrap_or(OUTPUT_SIZE));
        let options = capture_options(content, chart.renderer, viewport, None);
        let picture = ladybird::capture_offline(
            renderer,
            ladybird::Content::Html(&page(None)),
            viewport,
            options,
        )?;
        return ladybird::write_png(output, picture.view());
    }
    session::require_terminal()?;
    if chart.live || chart.interactive {
        return run_moving(chart, global);
    }
    let mut pages = Pages::new(global)?;
    let content = content(&read_input(chart)?)?;
    let options = session::options(global, global.trace.clone()).placeholders(chart.placeholder);
    let mut app = session::open(options)?;
    let shown = (|| {
        let area = area(&app, chart);
        let viewport = ladybird::page_viewport(&app, chart.viewport, Some(area))?;
        let background = Some(viewport.background);
        let options = capture_options(content, chart.renderer, viewport, background);
        let page = page(background);
        let picture = pages.capture(&mut app, ladybird::Content::Html(&page), viewport, options)?;
        app.show_frame(picture.view(), Fit::Shrink, Some(area))
            .map_err(Error::App)
    })();
    let closed = app.close().map_err(Error::App);
    shown.and(closed)
}

fn area(app: &App, chart: &Chart) -> GridSize {
    GridSize::new(
        chart.cols.map_or(app.grid().cols, NonZeroU16::get),
        chart.rows.map_or(DEFAULT_ROWS, NonZeroU16::get),
    )
}

fn read_input(chart: &Chart) -> Result<String, Error> {
    match &chart.input {
        Some(ChartInput::File(path)) => fs::read_to_string(path).map_err(|source| Error::Input {
            what: path.display().to_string(),
            source,
        }),
        Some(ChartInput::Stdin) | None => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .map_err(|source| Error::Input {
                    what: "stdin".to_owned(),
                    source,
                })?;
            Ok(text)
        }
    }
}

fn content(text: &str) -> Result<Chartable, Error> {
    match Json::parse(text) {
        Ok(option @ Json::Object(_)) => Ok(Chartable::Option(option)),
        Ok(_) => Err(Error::Chart(
            "ECharts option must be a JSON object".to_owned(),
        )),
        Err(_) if text.trim().is_empty() => Err(Error::Chart("chart input is empty".to_owned())),
        Err(_) => Ok(Chartable::Source(text.to_owned())),
    }
}

fn capture_options(
    content: Chartable,
    renderer: ChartRenderer,
    viewport: Viewport,
    background: Option<Rgba8>,
) -> CaptureOptions {
    let drawing = Drawing {
        scheme: viewport.color_scheme,
        renderer,
        background,
        still: true,
    };
    ladybird::rendered_capture(&spec(content, drawing))
}

pub(crate) fn spec(content: Chartable, drawing: Drawing) -> Json {
    let mut spec = drawing.entries();
    spec.push(match content {
        Chartable::Option(option) => ("option", option),
        Chartable::Source(source) => ("source", Json::from(source)),
    });
    Json::object(spec)
}

pub(crate) fn echarts_theme(scheme: ColorScheme) -> Json {
    match scheme {
        ColorScheme::Dark => Json::from("dark"),
        ColorScheme::Light => Json::Null,
    }
}

fn run_moving(chart: &Chart, global: &GlobalOptions) -> Result<(), Error> {
    let renderer = ladybird::start(global)?;
    let content = content(&read_input(chart)?)?;
    let options = session::options(global, global.trace.clone()).placeholders(chart.placeholder);
    let mut app = session::open(options)?;
    let shown = show_moving(&mut app, chart, renderer, content);
    let closed = app.close().map_err(Error::App);
    shown.and(closed)
}

fn show_moving(
    app: &mut App,
    chart: &Chart,
    renderer: LadybirdRenderer,
    content: Chartable,
) -> Result<(), Error> {
    let page = renderer.page();
    let mode = if chart.interactive {
        DisplayMode::Fullscreen { chrome_rows: 1 }
    } else {
        let GridSize { cols, rows } = area(app, chart);
        DisplayMode::Inline { cols, rows }
    };
    let surface = app
        .add_surface(
            mode,
            SurfaceOptions::default().interactive(chart.interactive),
            Some(Box::new(renderer)),
        )
        .map_err(Error::App)?;
    let viewport = ladybird::surface_viewport(app, surface);
    let drawing = Drawing {
        scheme: viewport.color_scheme,
        renderer: chart.renderer,
        background: Some(viewport.background),
        still: false,
    };
    page.load_html(&self::page(drawing.background))
        .map_err(Error::Ladybird)?;
    let spec = spec(content, drawing);
    if chart.interactive {
        // Show only the filename so long paths don't crowd the status bar.
        let name = match &chart.input {
            Some(ChartInput::File(path)) => path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned(),
            _ => "stdin".to_owned(),
        };
        app.set_status(&format!(
            " {name}{}",
            session::runtime_keys(Keyboard::current())
        ));
    }
    let mut started = false;
    // Track whether the initial chart drew so later JS errors warn instead of aborting.
    let mut drawn = false;
    loop {
        let event = match app.next(None).map_err(Error::App)? {
            Step::Event(Event::Surface(_, event)) => event,
            Step::Exit(Exit::Quit) => break,
            Step::Exit(exit) => return Err(Error::App(AppError::Interrupted(exit))),
            _ => continue,
        };
        match event {
            RendererEvent::Ready if !started => {
                started = true;
                page.post_message(&spec).map_err(Error::Ladybird)?;
                if chart.live {
                    follow_updates(page.clone());
                }
            }
            RendererEvent::Rendered => drawn = true,
            RendererEvent::Message(message)
                if message.get("done") == Some(&Json::Bool(true)) && !chart.interactive =>
            {
                break;
            }
            RendererEvent::Message(message) => {
                drawn |= message.get("drawn") == Some(&Json::Bool(true));
                if let Some(Json::String(why)) = message.get("failed") {
                    session::warn(app, &format!("update failed: {why}"));
                }
            }
            RendererEvent::Console(entry) if entry.level == ConsoleLevel::Error => {
                if !drawn {
                    return Err(Error::Chart(entry.text));
                }
                session::warn(app, &format!("chart error: {}", entry.text));
            }
            RendererEvent::Error(error) => {
                return Err(Error::App(AppError::Renderer(error)));
            }
            RendererEvent::Closed => {
                return Err(Error::Chart(
                    "Ladybird host stopped unexpectedly".to_owned(),
                ));
            }
            _ => {}
        }
    }
    app.remove_surface(surface).map_err(Error::App)
}

fn log_warning(message: std::fmt::Arguments<'_>) {
    tgk::log::write(Level::Warn, module_path!(), message);
}

fn follow_updates(page: Page) {
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().split(b'\n') {
            let line = match line {
                Ok(line) => line,
                Err(error) => {
                    log_warning(format_args!("couldn't read updates: {error}"));
                    break;
                }
            };
            let update = match String::from_utf8(line) {
                Ok(line) => update(&line),
                Err(_) => Err("skipping non-UTF-8 update".to_owned()),
            };
            let update = match update {
                Ok(Some(update)) => update,
                Ok(None) => continue,
                Err(why) => {
                    log_warning(format_args!("{why}"));
                    continue;
                }
            };
            if page
                .post_message(&Json::object([("update", update)]))
                .is_err()
            {
                return;
            }
        }
        let _ = page.post_message(&Json::object([("done", Json::Bool(true))]));
    });
}

/// Parses one JSONL update line for `tg chart --live` and `tg serve` feeds.
pub(crate) fn update(line: &str) -> Result<Option<Json>, String> {
    if line.trim().is_empty() {
        return Ok(None);
    }
    match Json::parse(line) {
        Ok(update @ Json::Object(_)) => Ok(Some(update)),
        _ => Err(format!(
            "skipping update (expected a JSON object): {line:.80}"
        )),
    }
}

pub(crate) fn page(background: Option<Rgba8>) -> String {
    ladybird::document(PAGE, &[&CHART_SCRIPTS[..], &[CHART]].concat(), background)
}

#[cfg(test)]
mod tests {
    use tgk::PixelSize;
    use tgk::ladybird::Wait;

    use super::*;

    #[test]
    fn options_are_json_objects_and_anything_else_is_code() {
        assert_eq!(
            content(r#"{"series": []}"#).unwrap(),
            Chartable::Option(Json::object([("series", Json::Array(Vec::new()))]))
        );
        let code = "option = { series: [] };";
        assert_eq!(content(code).unwrap(), Chartable::Source(code.to_owned()));
        assert!(content("[1, 2]").is_err());
        assert!(content("  \n").is_err());
    }

    #[test]
    fn the_page_gets_the_option_in_the_terminals_colors() {
        let viewport = Viewport::new(PixelSize::new(800, 400))
            .with_colors(ColorScheme::Dark, Rgba8::new(0x28, 0x2c, 0x34, 0xff));
        let options = capture_options(
            Chartable::Option(Json::object([("series", Json::Array(Vec::new()))])),
            ChartRenderer::Svg,
            viewport,
            Some(viewport.background),
        );
        assert_eq!(options.wait, Wait::Rendered);
        assert!(options.fail_on_errors);
        let script = options.script.unwrap();
        assert_eq!(
            script,
            "tgk._receive({\"theme\":\"dark\",\"renderer\":\"svg\",\"background\":\"#282c34\",\
             \"still\":true,\"option\":{\"series\":[]}});"
        );
        let live = spec(
            Chartable::Source("option = {};".to_owned()),
            Drawing {
                scheme: ColorScheme::Light,
                renderer: ChartRenderer::Canvas,
                background: None,
                still: false,
            },
        );
        assert_eq!(
            live.to_string(),
            "{\"theme\":null,\"renderer\":\"canvas\",\"background\":null,\"still\":false,\
             \"source\":\"option = {};\"}"
        );
    }

    #[test]
    fn the_page_holds_its_scripts_and_is_painted_on_the_charts_background() {
        let page = page(None);
        ladybird::assert_holds_scripts(&page, &CHART_SCRIPTS);
        ladybird::assert_holds_scripts(&page, &[CHART]);
        assert!(page.contains("version:\"6.1.0\""));
        ladybird::assert_painted_on(&self::page(Some(Rgba8::WHITE)), Rgba8::WHITE);
    }
}
