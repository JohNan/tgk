//! Golden-image validation suite for official ECharts examples and bundled custom series.
//!
//! Renders each example with Canvas (and a subset with SVG) using a real Ladybird host, checking
//! for JS/render errors, non-degenerate output, golden-image parity on macOS (`tests/golden/echarts/`),
//! and hover tooltip damage coverage on selected charts. Writes side-by-side diffs to
//! `target/golden/echarts/report.html`. Set `TGK_GOLDEN=update` (or run `cargo xtask golden --update`)
//! on macOS to refresh golden images. Skips cleanly if no Ladybird host is installed.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use tgk::json::Json;
use tgk::kernel::Downscaler;
use tgk::ladybird::{Capture, LadybirdRenderer};
use tgk::term::Modifiers;
use tgk::{
    AlphaMode, Buttons, ColorScheme, FrameBuffer, FrameView, InputEvent, PixelFormat, PixelPoint,
    PixelRect, PixelSize, PointerEvent, PointerKind, Region, Renderer, RendererEvent, Rgba8,
    Viewport,
};

use super::tests::{STILL, start};
use super::{EXAMPLES, Example};
use crate::chart::Drawing;
use crate::cli::value::{ChartRenderer, CssSize};
use crate::ladybird;

// Thumbnail-sized viewport chosen so device pixels divide evenly by `REDUCTION`.
const CSS: CssSize = CssSize::new(700, 524);
const RATIO: f32 = 2.0;
const REDUCTION: u32 = 4;
const TIMEOUT: Duration = Duration::from_secs(30);
const WORKERS: usize = 6;
// Pixelmatch perceptual YIQ threshold and max fraction of differing pixels.
const THRESHOLD: f64 = 0.1;
const TOLERANCE: f64 = 0.001;
// Lower bounds to catch blank or broken renders (valid examples have >=241 colors and >=2.6% ink).
const MIN_COLORS: usize = 64;
const MIN_DRAWN: f64 = 0.01;
// Golden images are rendered with macOS fonts, so pixel comparison only runs on macOS.
const COMPARED: bool = cfg!(target_os = "macos");

const GOLDEN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/golden/echarts");
const REPORT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/golden/echarts");

const SVG: [&str; 15] = [
    "line-simple",
    "area-stack-gradient",
    "bar-y-category-stack",
    "pie-nest",
    "bubble-gradient",
    "candlestick-sh",
    "heatmap-cartesian",
    "graph",
    "sunburst-drink",
    "sankey-energy",
    "gauge-car",
    "map-usa",
    "custom-profit",
    "custom-word-cloud",
    "custom-liquid-fill",
];

// Normalized (x, y) viewport coordinates for tooltip hover checks.
const POINTERS: [(&str, f64, f64); 8] = [
    ("line-aqi", 0.5, 0.5),
    ("bar-y-category-stack", 0.5, 0.5),
    ("pie-simple", 0.6, 0.5),
    ("candlestick-sh", 0.5, 0.5),
    ("heatmap-cartesian", 0.5, 0.5),
    ("map-usa", 0.45, 0.6),
    ("heatmap-cartesian-svg", 0.5, 0.5),
    ("map-usa-svg", 0.45, 0.6),
];

// Expected failures tracked here fail the suite if they start passing so we remove stale entries.
const EXCEPTIONS: [(&str, Check, &str); 2] = [
    ("heatmap-cartesian-svg", Check::Tooltip, SVG_OFFSETS),
    ("map-usa-svg", Check::Tooltip, SVG_OFFSETS),
];

const SVG_OFFSETS: &str = "Ladybird computes mouse offsetX/offsetY relative to each SVG shape \
                           instead of the root <svg> element, so ECharts' SVG hit-testing misses";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    Drawn,
    Picture,
    Reviewed,
    Tooltip,
}

// Tag tooltips with a known class and disable transition lag so hover tests can locate them.
const TOOLTIPS: &str = "echarts.registerPreprocessor((option) => [option.tooltip ?? []].flat()\
                        .filter((tooltip) => tooltip !== null && typeof tooltip === 'object')\
                        .forEach((tooltip) => Object.assign(tooltip, \
                        { className: 'tgk-tooltip', transitionDuration: 0 })));\n";

const TOOLTIP: &str = "(() => { const tip = document.querySelector('.tgk-tooltip'); \
                       if (!tip) return null; const style = getComputedStyle(tip); \
                       const box = tip.getBoundingClientRect(); \
                       return style.display === 'none' || style.visibility === 'hidden' || \
                       Number(style.opacity) === 0 || box.width === 0 || box.height === 0 ? \
                       null : \
                       [box.left, box.top, box.width, box.height]; })()";

#[derive(Debug, Clone, Copy)]
struct Run {
    example: &'static Example,
    renderer: ChartRenderer,
}

impl Run {
    fn id(&self) -> String {
        match self.renderer {
            ChartRenderer::Canvas => self.example.name.to_owned(),
            ChartRenderer::Svg => format!("{}-svg", self.example.name),
        }
    }
}

#[derive(Debug)]
struct Outcome {
    run: Run,
    problems: Vec<(Check, String)>,
    picture: Option<FrameBuffer>,
    reviewed: Reviewed,
}

#[derive(Debug)]
enum Reviewed {
    Missing,
    Uncompared,
    Unreadable(String),
    Resized(FrameBuffer),
    Compared {
        golden: FrameBuffer,
        differences: Vec<bool>,
    },
}

impl Reviewed {
    fn of(id: &str, picture: FrameView<'_>) -> Self {
        match golden(id) {
            Ok(None) => Self::Missing,
            Err(problem) => Self::Unreadable(problem),
            Ok(Some(golden)) => match differences(golden.view(), picture) {
                Some(differences) => Self::Compared {
                    golden,
                    differences,
                },
                None => Self::Resized(golden),
            },
        }
    }

    fn golden(&self) -> Option<&FrameBuffer> {
        match self {
            Self::Resized(golden) | Self::Compared { golden, .. } => Some(golden),
            Self::Missing | Self::Uncompared | Self::Unreadable(_) => None,
        }
    }

    fn differing(&self) -> Option<f64> {
        let Self::Compared { differences, .. } = self else {
            return None;
        };
        let count = differences.iter().filter(|&&differs| differs).count();
        #[expect(clippy::cast_precision_loss, reason = "a few hundred thousand pixels")]
        let share = count as f64 / differences.len().max(1) as f64;
        Some(share)
    }
}

impl Outcome {
    fn change(&self) -> Option<String> {
        let picture = self.picture.as_ref()?;
        match &self.reviewed {
            Reviewed::Missing => Some("no golden image exists".to_owned()),
            Reviewed::Uncompared => None,
            Reviewed::Unreadable(problem) => Some(problem.clone()),
            Reviewed::Resized(golden) => Some(format!(
                "golden image is {}, expected {}",
                golden.size(),
                picture.size()
            )),
            Reviewed::Compared { .. } => self.reviewed.differing().and_then(|share| {
                (share > TOLERANCE).then(|| {
                    format!(
                        "{:.2}% of pixels differ from golden (tolerance {:.2}%)",
                        share * 100.0,
                        TOLERANCE * 100.0
                    )
                })
            }),
        }
    }
}

#[test]
fn the_official_examples_render_as_reviewed() {
    let Some(host) = ladybird::development_host() else {
        return;
    };
    let update = std::env::var("TGK_GOLDEN").is_ok_and(|value| value == "update");
    assert!(
        COMPARED || !update,
        "golden images must be updated on macOS"
    );
    let _ = std::fs::remove_dir_all(REPORT);
    let runs: Vec<Run> = super::all()
        .map(|example| Run {
            example,
            renderer: ChartRenderer::Canvas,
        })
        .chain(SVG.iter().map(|name| Run {
            example: super::find(name).expect("listed SVG example should exist"),
            renderer: ChartRenderer::Svg,
        }))
        .collect();
    let mut outcomes = draw(&runs, &host);
    let mut failures = Vec::new();
    for outcome in &mut outcomes {
        failures.extend(judge(outcome, update));
    }
    failures.extend(stale_pictures(&runs, update));
    if update {
        replace_reviewed(&outcomes);
    }
    let reported: Vec<&Outcome> = outcomes
        .iter()
        .filter(|outcome| !outcome.problems.is_empty() || outcome.change().is_some())
        .collect();
    if !reported.is_empty() {
        let report = report(&reported, update);
        eprintln!("golden diff report written to {}", report.display());
    }
    assert!(
        failures.is_empty(),
        "{} of {} runs failed:\n{}",
        failures.len(),
        runs.len(),
        failures.join("\n")
    );
}

fn draw(runs: &[Run], host: &Path) -> Vec<Outcome> {
    // Schedule hover-tested runs first since they take longest.
    let mut order: Vec<usize> = (0..runs.len()).collect();
    order.sort_by_key(|&index| !POINTERS.iter().any(|(id, ..)| *id == runs[index].id()));
    let next = AtomicUsize::new(0);
    let mut outcomes: Vec<(usize, Outcome)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..WORKERS)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    while let Some(&index) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
                        done.push((index, check(runs[index], host)));
                    }
                    done
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("worker should finish"))
            .collect()
    });
    outcomes.sort_by_key(|&(index, _)| index);
    outcomes.into_iter().map(|(_, outcome)| outcome).collect()
}

fn judge(outcome: &mut Outcome, update: bool) -> Vec<String> {
    let id = outcome.run.id();
    if !update && let Some(change) = outcome.change() {
        outcome.problems.push((Check::Reviewed, change));
    }
    let mut failures = Vec::new();
    for &(_, check, reason) in EXCEPTIONS.iter().filter(|(known, ..)| *known == id) {
        if outcome.problems.iter().any(|(failed, _)| *failed == check) {
            eprintln!("{id}: expected {check:?} failure ({reason})");
        } else {
            failures.push(format!(
                "{id} passed {check:?} unexpectedly (remove from EXCEPTIONS: {reason})"
            ));
        }
    }
    let unknown: Vec<&str> = outcome
        .problems
        .iter()
        .filter(|&&(check, _)| known(&id, check).is_none())
        .map(|(_, problem)| problem.as_str())
        .collect();
    if !unknown.is_empty() {
        failures.push(format!("{id}: {}", unknown.join("; ")));
    }
    failures
}

fn known(id: &str, check: Check) -> Option<&'static str> {
    EXCEPTIONS
        .iter()
        .find(|&&(known, failing, _)| known == id && failing == check)
        .map(|&(.., reason)| reason)
}

fn replace_reviewed(outcomes: &[Outcome]) {
    std::fs::create_dir_all(GOLDEN).expect("should create golden directory");
    for outcome in outcomes.iter().filter(|outcome| outcome.change().is_some()) {
        if let Some(picture) = &outcome.picture {
            let path = Path::new(GOLDEN).join(format!("{}.png", outcome.run.id()));
            ladybird::write_png(&path, picture.view()).unwrap_or_else(|error| panic!("{error}"));
        }
    }
}

fn viewport() -> Viewport {
    Viewport::new(ladybird::css_size(CSS, RATIO))
        .with_device_pixel_ratio(RATIO)
        .with_colors(ColorScheme::Light, Rgba8::WHITE)
}

fn check(run: Run, host: &Path) -> Outcome {
    let mut outcome = Outcome {
        run,
        problems: Vec::new(),
        picture: None,
        reviewed: Reviewed::Missing,
    };
    let viewport = viewport();
    let (mut renderer, events) = start(host, viewport);
    let drawing = Drawing {
        renderer: run.renderer,
        ..STILL
    };
    let mut options = ladybird::rendered_capture(&run.example.spec(drawing)).timeout(TIMEOUT);
    options.script = options.script.map(|script| format!("{TOOLTIPS}{script}"));
    match Capture::new(options, viewport, Instant::now()).run(&mut renderer, &events) {
        Ok(picture) => {
            let reduced = reduce(picture.view());
            if let Some(problem) = degenerate(reduced.view()) {
                outcome.problems.push((Check::Picture, problem));
            }
            outcome.reviewed = if COMPARED {
                Reviewed::of(&run.id(), reduced.view())
            } else {
                Reviewed::Uncompared
            };
            outcome.picture = Some(reduced);
            let id = run.id();
            if let Some(&(_, x, y)) = POINTERS.iter().find(|(name, ..)| *name == id)
                && let Err(problem) = hover(&mut renderer, &events, x, y)
            {
                outcome.problems.push((Check::Tooltip, problem));
            }
        }
        Err(error) => outcome
            .problems
            .push((Check::Drawn, format!("render failed: {error}"))),
    }
    let _ = renderer.stop();
    outcome
}

fn degenerate(picture: FrameView<'_>) -> Option<String> {
    let size = picture.size();
    let mut colors: HashMap<[u8; 4], u32> = HashMap::new();
    for y in 0..size.height {
        for &pixel in picture.row(y).as_chunks::<4>().0 {
            *colors.entry(pixel).or_default() += 1;
        }
    }
    let background = colors.values().copied().max().unwrap_or_default();
    let total = u32::try_from(size.area()).expect("thumbnail area fits in u32");
    let drawn = 1.0 - f64::from(background) / f64::from(total.max(1));
    (colors.len() < MIN_COLORS || drawn < MIN_DRAWN).then(|| {
        format!(
            "degenerate image: {} colors, {:.2}% non-background",
            colors.len(),
            drawn * 100.0
        )
    })
}

fn reduce(picture: FrameView<'_>) -> FrameBuffer {
    let size = picture.size();
    let reduced = PixelSize::new(size.width / REDUCTION, size.height / REDUCTION);
    let (rgba, opaque) = picture.to_straight_rgba();
    let mut pixels = vec![0; usize::try_from(reduced.area()).expect("thumbnail fits") * 4];
    Downscaler::new(size, reduced).run(&rgba, &mut pixels, PixelFormat::Rgba8, opaque);
    FrameBuffer::from_pixels(pixels, reduced, PixelFormat::Rgba8, AlphaMode::Straight)
        .expect("buffer size matches dimensions")
}

fn golden(id: &str) -> Result<Option<FrameBuffer>, String> {
    let path = Path::new(GOLDEN).join(format!("{id}.png"));
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    tgk::png::decode(&bytes)
        .map(Some)
        .map_err(|error| format!("{}: {error}", path.display()))
}

fn differences(golden: FrameView<'_>, picture: FrameView<'_>) -> Option<Vec<bool>> {
    if golden.size() != picture.size() {
        return None;
    }
    let mut differences = Vec::new();
    for y in 0..picture.size().height {
        let pairs = golden
            .row(y)
            .as_chunks::<4>()
            .0
            .iter()
            .zip(picture.row(y).as_chunks::<4>().0);
        differences.extend(pairs.map(|(&golden, &picture)| distance(golden, picture) >= THRESHOLD));
    }
    Some(differences)
}

// Perceptual YIQ color distance (pixelmatch formula), composited over white and normalized to 0..1.
fn distance(a: [u8; 4], b: [u8; 4]) -> f64 {
    const MAX: f64 = 35215.0;
    let yiq = |[red, green, blue, alpha]: [u8; 4]| {
        let over_white =
            |channel: u8| 255.0 + (f64::from(channel) - 255.0) * f64::from(alpha) / 255.0;
        let (red, green, blue) = (over_white(red), over_white(green), over_white(blue));
        (
            red * 0.298_895_31 + green * 0.586_622_47 + blue * 0.114_482_23,
            red * 0.595_977_99 - green * 0.274_176_10 - blue * 0.321_801_89,
            red * 0.211_470_17 - green * 0.522_617_11 + blue * 0.311_146_94,
        )
    };
    let (y1, i1, q1) = yiq(a);
    let (y2, i2, q2) = yiq(b);
    (0.5053 * (y1 - y2).powi(2) + 0.299 * (i1 - i2).powi(2) + 0.1957 * (q1 - q2).powi(2)) / MAX
}

fn hover(
    renderer: &mut LadybirdRenderer,
    events: &Receiver<RendererEvent>,
    x: f64,
    y: f64,
) -> Result<(), String> {
    let size = viewport().size;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "normalized coordinates in a small viewport"
    )]
    let at = |share: f64, side: u32| (share * f64::from(side)) as u32;
    let position = PixelPoint::new(at(x, size.width), at(y, size.height));
    renderer
        .input(InputEvent::Pointer(PointerEvent {
            kind: PointerKind::Move,
            position,
            buttons: Buttons::NONE,
            modifiers: Modifiers::NONE,
            clicks: 0,
        }))
        .map_err(|error| format!("couldn't move pointer: {error}"))?;
    let page = renderer.page();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut damage = Region::default();
    let mut tooltip = None;
    let mut asked = None;
    while Instant::now() < deadline {
        match events.recv_timeout(Duration::from_millis(50)) {
            Ok(RendererEvent::Frame(frame)) => damage = damage.union(frame.damage()),
            Ok(RendererEvent::Reply { request, result }) if Some(request) == asked => {
                asked = None;
                match result {
                    Ok(Json::Null) => {}
                    Ok(rect) => tooltip = Some(device_box(&rect, size)?),
                    Err(error) => return Err(format!("couldn't query tooltip: {error}")),
                }
            }
            Ok(RendererEvent::Console(entry)) if entry.level == tgk::ConsoleLevel::Error => {
                return Err(format!("page error on hover: {}", entry.text));
            }
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err("Ladybird host stopped".to_owned()),
        }
        match tooltip {
            Some(tooltip) if Region::from_rects([tooltip]).difference(&damage).is_empty() => {
                return Ok(());
            }
            None if asked.is_none() => {
                asked = Some(
                    page.evaluate(TOOLTIP)
                        .map_err(|error| format!("couldn't query tooltip: {error}"))?,
                );
            }
            _ => {}
        }
    }
    Err(match tooltip {
        Some(tooltip) => format!(
            "frame damage {:?} missed part of tooltip at {tooltip}",
            damage.bounds()
        ),
        None => format!(
            "no tooltip appeared with pointer at ({}, {})",
            position.x, position.y
        ),
    })
}

fn device_box(rect: &Json, size: PixelSize) -> Result<PixelRect, String> {
    let edge = |index| {
        rect.at(index)
            .and_then(Json::as_f64)
            .ok_or_else(|| format!("invalid tooltip rect: {rect}"))
    };
    let ratio = f64::from(RATIO);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "box inside a small viewport"
    )]
    let device = |css: f64| (css * ratio).max(0.0) as u32;
    PixelRect::from_edges(
        device(edge(0)?.ceil()),
        device(edge(1)?.ceil()),
        device((edge(0)? + edge(2)?).floor()),
        device((edge(1)? + edge(3)?).floor()),
    )
    .and_then(|tooltip| tooltip.intersection(PixelRect::from_size(size)))
    .ok_or_else(|| format!("tooltip is outside viewport: {rect}"))
}

fn stale_pictures(runs: &[Run], update: bool) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(GOLDEN) else {
        return Vec::new();
    };
    let mut stale = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let id = name.strip_suffix(".png").unwrap_or(&name);
        if name == "README.md" || runs.iter().any(|run| run.id() == id) {
            continue;
        }
        if update {
            let _ = std::fs::remove_file(entry.path());
        } else {
            stale.push(format!(
                "{GOLDEN}/{name} is an unused golden image; remove it"
            ));
        }
    }
    stale
}

fn report(outcomes: &[&Outcome], update: bool) -> PathBuf {
    let directory = PathBuf::from(REPORT);
    std::fs::create_dir_all(&directory).expect("should create report directory");
    let write = |name: &str, bytes: &[u8]| {
        std::fs::write(directory.join(name), bytes)
            .unwrap_or_else(|error| panic!("{name}: {error}"));
    };
    let mut html = String::from(
        "<!doctype html>\n<meta charset=\"utf-8\">\n<title>ECharts Golden Diff Report</title>\n\
         <style>body { font: 14px sans-serif; margin: 1em } section { margin: 0 0 2em } \
         figure { display: inline-block; margin: 0 1em 0 0 } figcaption { color: #666 } \
         img { border: 1px solid #ccc } p { margin: .2em 0 }</style>\n",
    );
    let _ = writeln!(
        html,
        "<h1>ECharts Golden Diff Report</h1>\n<p>{} runs {} (showing golden, new, and red diff).</p>",
        outcomes.len(),
        if update {
            "updated or failed"
        } else {
            "differed, failed, or have no golden image"
        }
    );
    for outcome in outcomes {
        let id = outcome.run.id();
        let _ = writeln!(
            html,
            "<section><h2>{id}</h2><p>{} · {}</p>",
            escape(outcome.run.example.title),
            outcome.run.renderer
        );
        for &(check, ref problem) in &outcome.problems {
            let _ = match known(&id, check) {
                Some(reason) => writeln!(
                    html,
                    "<p>{} (known: {})</p>",
                    escape(problem),
                    escape(reason)
                ),
                None => writeln!(html, "<p>{}</p>", escape(problem)),
            };
        }
        if update && let Some(change) = outcome.change() {
            let _ = match &outcome.reviewed {
                Reviewed::Missing => writeln!(html, "<p>Added new golden image.</p>"),
                Reviewed::Uncompared => Ok(()),
                Reviewed::Compared { .. } => writeln!(
                    html,
                    "<p>Updated golden ({:.3}% pixels changed).</p>",
                    outcome.reviewed.differing().unwrap_or_default() * 100.0
                ),
                Reviewed::Resized(_) | Reviewed::Unreadable(_) => {
                    writeln!(html, "<p>Replaced golden ({}).</p>", escape(&change))
                }
            };
        }
        if let Some(golden) = outcome.reviewed.golden() {
            write(
                &format!("{id}.reviewed.png"),
                &tgk::png::encode(golden.view()),
            );
            let _ = writeln!(html, "{}", figure(&format!("{id}.reviewed.png"), "golden"));
        }
        if let Reviewed::Compared {
            golden,
            differences,
        } = &outcome.reviewed
        {
            let difference = difference(golden.view(), differences);
            write(
                &format!("{id}.difference.png"),
                &tgk::png::encode(difference.view()),
            );
        }
        if let Some(picture) = &outcome.picture {
            write(&format!("{id}.png"), &tgk::png::encode(picture.view()));
            let _ = writeln!(html, "{}", figure(&format!("{id}.png"), "new"));
            if matches!(outcome.reviewed, Reviewed::Compared { .. }) {
                let _ = writeln!(html, "{}", figure(&format!("{id}.difference.png"), "diff"));
            }
        }
        html.push_str("</section>\n");
    }
    let path = directory.join("report.html");
    write("report.html", html.as_bytes());
    path
}

fn figure(image: &str, caption: &str) -> String {
    format!("<figure><img src=\"{image}\"><figcaption>{caption}</figcaption></figure>")
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn difference(golden: FrameView<'_>, differences: &[bool]) -> FrameBuffer {
    let size = golden.size();
    let mut pixels = Vec::with_capacity(differences.len() * 4);
    let reviewed = (0..size.height).flat_map(|y| golden.row(y).as_chunks::<4>().0.iter());
    for (&[red, green, blue, _], &differs) in reviewed.zip(differences) {
        if differs {
            pixels.extend_from_slice(&[0xff, 0, 0, 0xff]);
        } else {
            let gray = u8::try_from(
                (u32::from(red) * 299 + u32::from(green) * 587 + u32::from(blue) * 114) / 1000 / 4
                    + 191,
            )
            .unwrap_or(u8::MAX);
            pixels.extend_from_slice(&[gray, gray, gray, 0xff]);
        }
    }
    FrameBuffer::from_pixels(pixels, size, PixelFormat::Rgba8, AlphaMode::Straight)
        .expect("buffer size matches dimensions")
}

#[test]
fn pictures_unlike_their_reviewed_ones_fail_once_unless_they_replace_them() {
    let run = Run {
        example: &EXAMPLES[0],
        renderer: ChartRenderer::Canvas,
    };
    let picture = |size| FrameBuffer::new(size, PixelFormat::Rgba8, AlphaMode::Straight);
    let small = PixelSize::new(4, 4);
    let reviewed = |which| match which {
        0 => Reviewed::Missing,
        1 => Reviewed::Unreadable("line-simple.png: not a PNG file".to_owned()),
        2 => Reviewed::Resized(picture(PixelSize::new(2, 2))),
        // 1 of 16 pixels differs (6.25%).
        _ => Reviewed::Compared {
            golden: picture(small),
            differences: (0..16).map(|index| index == 5).collect(),
        },
    };
    let problems = [
        "no golden image exists",
        "line-simple.png: not a PNG file",
        "golden image is 2×2, expected 4×4",
        "6.25% of pixels differ from golden (tolerance 0.10%)",
    ];
    for (which, problem) in problems.into_iter().enumerate() {
        let outcome = |update| {
            let mut outcome = Outcome {
                run,
                problems: Vec::new(),
                picture: Some(picture(small)),
                reviewed: reviewed(which),
            };
            let failures = judge(&mut outcome, update);
            (outcome, failures)
        };
        let (checked, failures) = outcome(false);
        assert_eq!(checked.problems, [(Check::Reviewed, problem.to_owned())]);
        assert_eq!(failures, [format!("line-simple: {problem}")]);
        let (updated, failures) = outcome(true);
        assert!(
            updated.problems.is_empty() && failures.is_empty(),
            "{failures:?}"
        );
        assert_eq!(updated.change().as_deref(), Some(problem));
    }
    let mut alike = Outcome {
        run,
        problems: Vec::new(),
        picture: Some(picture(small)),
        reviewed: Reviewed::Compared {
            golden: picture(small),
            differences: vec![false; 16],
        },
    };
    assert!(judge(&mut alike, false).is_empty() && alike.change().is_none());
    let undrawn = Outcome {
        run,
        problems: Vec::new(),
        picture: None,
        reviewed: Reviewed::Missing,
    };
    assert!(undrawn.change().is_none());
    let mut uncompared = Outcome {
        run,
        problems: Vec::new(),
        picture: Some(picture(small)),
        reviewed: Reviewed::Uncompared,
    };
    assert!(judge(&mut uncompared, false).is_empty() && uncompared.change().is_none());
}
