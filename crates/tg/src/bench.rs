//! `tg bench`: benchmarks the graphics pipeline across transports, strategies, and workloads.
//!
//! Each run warms up, measures accepted FPS, engine encode time, fence RTT, pixel throughput,
//! resolution scaling, and local terminal CPU usage, then stops motion to measure refinement
//! latency back to full resolution.

mod cpu;

use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tgk::json::Json;
use tgk::ladybird::{LadybirdError, LadybirdRenderer};
use tgk::term::{self, Capabilities, Graphics};
use tgk::{
    App, AppError, DisplayMode, DynamicResolution, Event, FrameRecord, Options, PixelSize,
    RendererEvent, Shortcuts, Step, Strategy, Summary, SurfaceId, SurfaceOptions,
    SyntheticRenderer, Transport, Workload,
};

use self::cpu::Process;
use crate::Error;
use crate::cli::value::{self, BenchRenderer};
use crate::cli::{Bench, GlobalOptions};
use crate::ladybird;
use crate::pages::{self, DemoPage, Mover};
use crate::session;

const DURATION: Duration = Duration::from_secs(2);
const WARM_UP: Duration = Duration::from_millis(500);
const SETTLE: Duration = Duration::from_secs(1);
// Poll often enough that we never overflow the surface metrics ring buffer even at max FPS.
const POLL: Duration = Duration::from_millis(100);
const STATUS_EVERY: Duration = Duration::from_millis(250);
const FULL: f64 = 0.999;
const LOAD_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq)]
struct Spec {
    workload: Workload,
    transport: Transport,
    strategy: Strategy,
}

impl Spec {
    fn label(self) -> String {
        format!(
            "{} {} {}",
            self.workload.name(),
            self.transport.key(),
            self.strategy
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Refinement {
    NotScaled,
    Refined { sent: Duration, shown: Duration },
    Missing,
}

#[derive(Debug, Clone)]
struct Run {
    spec: Spec,
    surface: PixelSize,
    frames: Vec<FrameRecord>,
    measured: Duration,
    terminal_cpu: Option<Duration>,
    refinement: Refinement,
}

#[derive(Debug, Clone, PartialEq)]
struct Stats {
    frames: usize,
    lost: usize,
    fps: f64,
    engine_mean: Duration,
    engine_p95: Duration,
    rtt_p50: Option<Duration>,
    rtt_p95: Option<Duration>,
    payload_per_second: f64,
    written_per_second: f64,
    pixel_share: f64,
    scales: Vec<(f64, f64)>,
    tiled_share: f64,
    terminal_cpu: Option<f64>,
}

#[derive(Debug)]
struct Setting {
    renderer: BenchRenderer,
    terminal: (String, Option<String>),
    process: Option<Process>,
    max_fps: f64,
    duration: Duration,
}

pub(crate) fn run(bench: &Bench, global: &GlobalOptions) -> Result<(), Error> {
    let duration = bench.duration.map_or(DURATION, value::Seconds::get);
    let (capabilities, max_fps) = probe(session::options(global, None))?;
    let transports = match session::transport(global) {
        Some(transport) => {
            require(transport, &capabilities.graphics)?;
            vec![transport]
        }
        None => Transport::working(&capabilities.graphics).collect(),
    };
    let setting = Setting {
        renderer: bench.renderer,
        terminal: identity(&capabilities),
        process: capabilities
            .graphics
            .is_local()
            .then(Process::terminal)
            .flatten(),
        max_fps,
        duration,
    };
    let runner = Runner {
        global,
        setting: &setting,
    };
    let workloads = match bench.workload {
        value::Workload::All => Workload::ALL.to_vec(),
        value::Workload::Motion => vec![Workload::Motion],
        value::Workload::Partial => vec![Workload::Partial],
        value::Workload::Text => vec![Workload::Text],
    };
    let runs = runner.matrix(&workloads, &transports)?;
    let report = if bench.json {
        let mut report = json_report(&setting, &runs).pretty();
        report.push('\n');
        report
    } else {
        text_report(&setting, &runs)
    };
    io::stdout()
        .lock()
        .write_all(report.as_bytes())
        .map_err(Error::Output)
}

fn probe(options: Options) -> Result<(Capabilities, f64), Error> {
    let app = App::open(options).map_err(Error::App)?;
    let capabilities = app.capabilities().clone();
    let max_fps = app.max_fps();
    app.close().map_err(Error::App)?;
    if !capabilities.graphics.is_supported() {
        return Err(Error::App(AppError::no_graphics(&capabilities)));
    }
    Ok((capabilities, max_fps))
}

// Stop early if the probe ruled out `transport`. Untested transports still run, and any frames
// the terminal rejects count as lost.
fn require(transport: Transport, graphics: &Graphics) -> Result<(), Error> {
    let probed = match transport {
        Transport::SharedMemory => &graphics.shared_memory,
        Transport::TempFile => &graphics.temp_file,
        _ => &graphics.inline,
    };
    let reason = match probed {
        term::Transport::Failed(error) => error.clone(),
        term::Transport::NoReply => probed.to_string(),
        _ => return Ok(()),
    };
    Err(Error::Transport { transport, reason })
}

fn identity(capabilities: &Capabilities) -> (String, Option<String>) {
    match &capabilities.version {
        Some(version) => (version.name.clone(), version.version.clone()),
        None => (
            capabilities
                .environment
                .term_program
                .clone()
                .unwrap_or_else(|| "unknown".to_owned()),
            capabilities.environment.term_program_version.clone(),
        ),
    }
}

fn strategies(transport: Transport) -> &'static [Strategy] {
    if transport.can_tile() {
        &[Strategy::Single, Strategy::Tiled]
    } else {
        &[Strategy::Single]
    }
}

struct Runner<'a> {
    global: &'a GlobalOptions,
    setting: &'a Setting,
}

impl Runner<'_> {
    fn matrix(&self, workloads: &[Workload], transports: &[Transport]) -> Result<Vec<Run>, Error> {
        let specs: Vec<Spec> = workloads
            .iter()
            .flat_map(|&workload| {
                transports.iter().flat_map(move |&transport| {
                    strategies(transport).iter().map(move |&strategy| Spec {
                        workload,
                        transport,
                        strategy,
                    })
                })
            })
            .collect();
        specs
            .iter()
            .enumerate()
            .map(|(index, &spec)| self.run(spec, (index + 1, specs.len())))
            .collect()
    }

    fn run(&self, spec: Spec, (index, total): (usize, usize)) -> Result<Run, Error> {
        let trace = self
            .global
            .trace
            .as_deref()
            .map(|path| run_trace(path, index, spec));
        let options = session::options(self.global, trace).transport(Some(spec.transport));
        let options = match spec.strategy {
            Strategy::Tiled => options
                .tiling_threshold(1.0)
                .dynamic_resolution(DynamicResolution::Off),
            _ => options.tiling_threshold(0.0),
        };
        let host = match self.setting.renderer {
            BenchRenderer::Synthetic => None,
            BenchRenderer::Ladybird => Some(ladybird::start(self.global)?),
        };
        let mut app = App::open(options).map_err(Error::App)?;
        let label = format!("{index}/{total} {}", spec.label());
        let measured = measure(&mut app, spec, host, self.setting, &label);
        let closed = app.close().map_err(Error::App);
        let run = measured?;
        closed?;
        Ok(run)
    }
}

// Writes per-run trace files beside `TGK_TRACE`, e.g. `bench-3-motion-shm-single.json`.
fn run_trace(path: &Path, index: usize, spec: Spec) -> PathBuf {
    let stem = path
        .file_stem()
        .map_or_else(|| "trace".into(), |stem| stem.to_string_lossy());
    let mut name = format!(
        "{stem}-{index}-{}-{}-{}",
        spec.workload.name(),
        spec.transport.key(),
        spec.strategy
    );
    if let Some(extension) = path.extension() {
        name.push('.');
        name.push_str(&extension.to_string_lossy());
    }
    path.with_file_name(name)
}

fn measure(
    app: &mut App,
    spec: Spec,
    host: Option<LadybirdRenderer>,
    setting: &Setting,
    label: &str,
) -> Result<Run, Error> {
    let (surface, mover) = present(app, spec.workload, host)?;
    let size = app.surface_size(surface).unwrap_or_default();
    let stop = Shortcuts::default()
        .quit
        .first()
        .map_or_else(String::new, |quit| format!(" | {quit} stops"));
    let status = |app: &mut App, what: &str| {
        app.set_status(&format!("tg bench | {label} | {what}{stop}"));
    };
    let mut collector = Collector {
        surface,
        records: Vec::new(),
        taken_through: 0,
    };
    status(app, "warming up");
    let warm_up = WARM_UP.min(setting.duration / 2);
    collector.run_until(app, Instant::now() + warm_up, |_, _, _| Ok(false))?;
    let cpu_before = setting.process.as_ref().and_then(Process::cpu_time);
    let from = Instant::now();
    let mut shown = from;
    let seconds = setting.duration.as_secs_f64();
    collector.run_until(app, from + setting.duration, |_, app, now| {
        if now.duration_since(shown) >= STATUS_EVERY {
            shown = now;
            let elapsed = now.duration_since(from).as_secs_f64();
            status(app, &format!("measuring {elapsed:.1} / {seconds:.1} s"));
        }
        Ok(false)
    })?;
    let to = Instant::now();
    let cpu_after = setting.process.as_ref().and_then(Process::cpu_time);
    mover.set_moving(false)?;
    let scaled = app
        .metrics(surface)
        .and_then(|metrics| metrics.records().last().map(|record| record.scale < FULL))
        .unwrap_or(false);
    status(app, "settling");
    collector.run_until(app, to + SETTLE, |collector, app, _| {
        Ok(collector.has_all_sent_before(app, to) && (!scaled || collector.refinement().is_some()))
    })?;
    let refinement = match (scaled, collector.refinement()) {
        (false, _) => Refinement::NotScaled,
        (true, Some(refinement)) => refinement,
        (true, None) => Refinement::Missing,
    };
    let frames = collector
        .records
        .into_iter()
        .filter(|record| record.sent_at >= from && record.sent_at < to)
        .collect();
    Ok(Run {
        spec,
        surface: size,
        frames,
        measured: to.duration_since(from),
        terminal_cpu: cpu_before
            .zip(cpu_after)
            .map(|(before, after)| after.saturating_sub(before)),
        refinement,
    })
}

fn present(
    app: &mut App,
    workload: Workload,
    host: Option<LadybirdRenderer>,
) -> Result<(SurfaceId, Mover), Error> {
    let mode = DisplayMode::Fullscreen { chrome_rows: 1 };
    let Some(renderer) = host else {
        let (renderer, control) = SyntheticRenderer::new(workload);
        let surface = app
            .add_surface(mode, SurfaceOptions::default(), Some(Box::new(renderer)))
            .map_err(Error::App)?;
        return Ok((surface, Mover::Synthetic(control)));
    };
    let page = DemoPage::moving_as(workload).expect("every workload maps to a demo page");
    let shown = renderer.page();
    let surface = app
        .add_surface(mode, SurfaceOptions::default(), Some(Box::new(renderer)))
        .map_err(Error::App)?;
    let viewport = ladybird::surface_viewport(app, surface);
    shown
        .load_html(&page.html(viewport.background))
        .map_err(Error::Ladybird)?;
    let deadline = Instant::now() + LOAD_TIMEOUT;
    loop {
        match app.next(Some(deadline)).map_err(Error::App)? {
            Step::Event(Event::Surface(_, RendererEvent::Ready)) => break,
            Step::Event(Event::Surface(_, event)) => ladybird::failed(event)?,
            Step::Exit(exit) => return Err(Error::App(AppError::Interrupted(exit))),
            Step::Timeout => {
                return Err(Error::Ladybird(LadybirdError::Timeout {
                    what: "load the page",
                }));
            }
            _ => {}
        }
    }
    pages::start(&shown, viewport, true)?;
    Ok((surface, Mover::Page(shown)))
}

struct Collector {
    surface: SurfaceId,
    records: Vec<FrameRecord>,
    taken_through: u64,
}

impl Collector {
    fn run_until(
        &mut self,
        app: &mut App,
        until: Instant,
        mut done: impl FnMut(&Self, &mut App, Instant) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        loop {
            let now = Instant::now();
            if now >= until {
                return Ok(());
            }
            match app
                .next(Some((now + POLL).min(until)))
                .map_err(Error::App)?
            {
                Step::Exit(exit) => return Err(Error::App(AppError::Interrupted(exit))),
                Step::Event(Event::Surface(_, event)) => ladybird::failed(event)?,
                _ => {}
            }
            self.take(app);
            if done(self, app, Instant::now())? {
                return Ok(());
            }
        }
    }

    // Drain frames through the latest settled one (answered or rejected). Unanswered earlier
    // frames are lost because fences are acknowledged in order.
    fn take(&mut self, app: &App) {
        let Some(metrics) = app.metrics(self.surface) else {
            return;
        };
        let answered = metrics
            .records()
            .filter(|record| record.rtt.is_some() || record.rejected)
            .map(|record| record.seq)
            .max()
            .unwrap_or(0);
        for record in metrics.records() {
            if record.seq <= self.taken_through {
                continue;
            }
            if record.rtt.is_none() && record.seq > answered {
                break;
            }
            self.records.push(*record);
            self.taken_through = record.seq;
        }
    }

    fn has_all_sent_before(&self, app: &App, instant: Instant) -> bool {
        app.metrics(self.surface).is_none_or(|metrics| {
            metrics
                .records()
                .filter(|record| record.sent_at < instant)
                .all(|record| record.seq <= self.taken_through)
        })
    }

    fn refinement(&self) -> Option<Refinement> {
        let last = self
            .records
            .iter()
            .filter(|record| record.scale < FULL)
            .map(|record| record.sent_at)
            .max()?;
        // Skip lost and rejected frames: tgk redraws after those, and the redraw is what shows.
        let (sent, rtt) = self
            .records
            .iter()
            .filter(|record| record.sent_at > last && record.scale >= FULL)
            .find_map(|record| Some((record.sent_at.duration_since(last), record.rtt?)))?;
        Some(Refinement::Refined {
            sent,
            shown: sent + rtt,
        })
    }
}

fn stats(run: &Run) -> Stats {
    let frames = &run.frames;
    let mut rtts: Vec<Duration> = frames.iter().filter_map(|record| record.rtt).collect();
    rtts.sort_unstable();
    let mut engine: Vec<Duration> = frames.iter().map(|record| record.encode).collect();
    engine.sort_unstable();
    let seconds = run.measured.as_secs_f64().max(f64::EPSILON);
    let count = number(frames.len()).max(1.0);
    let sum = |field: fn(&FrameRecord) -> u64| -> f64 {
        number_u64(frames.iter().map(field).sum::<u64>())
    };
    let surface_pixels = f64::from(run.surface.width) * f64::from(run.surface.height);
    let mut scales: Vec<(f64, usize)> = Vec::new();
    for record in frames {
        match scales
            .iter_mut()
            .find(|(scale, _)| (scale - record.scale).abs() < 0.005)
        {
            Some((_, count)) => *count += 1,
            None => scales.push((record.scale, 1)),
        }
    }
    scales.sort_by(|a, b| b.0.total_cmp(&a.0));
    let tiled = frames
        .iter()
        .filter(|record| record.strategy == Strategy::Tiled)
        .count();
    let engine_total: Duration = engine.iter().sum();
    Stats {
        frames: frames.len(),
        lost: frames.len() - rtts.len(),
        fps: number(rtts.len()) / seconds,
        engine_mean: engine_total
            .checked_div(u32::try_from(frames.len()).unwrap_or(u32::MAX))
            .unwrap_or_default(),
        engine_p95: Summary::percentile(&engine, 95).unwrap_or_default(),
        rtt_p50: Summary::percentile(&rtts, 50),
        rtt_p95: Summary::percentile(&rtts, 95),
        payload_per_second: sum(|record| number_to_u64(record.payload)) / seconds,
        written_per_second: sum(|record| number_to_u64(record.bytes)) / seconds,
        pixel_share: sum(|record| record.pixels) / count / surface_pixels.max(1.0),
        scales: scales
            .into_iter()
            .map(|(scale, frames)| (scale, number(frames) / count))
            .collect(),
        tiled_share: number(tiled) / count,
        terminal_cpu: run
            .terminal_cpu
            .map(|cpu| cpu.as_secs_f64() / seconds * 100.0),
    }
}

fn number(count: usize) -> f64 {
    f64::from(u32::try_from(count).unwrap_or(u32::MAX))
}

fn number_to_u64(count: usize) -> u64 {
    u64::try_from(count).unwrap_or(u64::MAX)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "byte and pixel totals stay far below 2^52"
)]
fn number_u64(count: u64) -> f64 {
    count as f64
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn scale_text(scales: &[(f64, f64)]) -> String {
    let most = scales.iter().max_by(|a, b| a.1.total_cmp(&b.1));
    match most {
        None => "-".to_owned(),
        Some((scale, share)) if *share > 0.999 => format!("{scale:.2}"),
        Some((scale, share)) => format!("{scale:.2} {:.0}%", share * 100.0),
    }
}

fn refinement_text(refinement: Refinement) -> String {
    match refinement {
        Refinement::NotScaled => "-".to_owned(),
        Refinement::Refined { sent, shown } => {
            format!("{:.0}/{:.0}", millis(sent), millis(shown))
        }
        Refinement::Missing => format!("> {:.0} s", SETTLE.as_secs_f64()),
    }
}

fn text_report(setting: &Setting, runs: &[Run]) -> String {
    let mut out = String::new();
    let (name, version) = &setting.terminal;
    let _ = write!(out, "tg bench: {name}");
    if let Some(version) = version {
        let _ = write!(out, " {version}");
    }
    if let Some(run) = runs.first() {
        let _ = write!(out, ", {}x{} px", run.surface.width, run.surface.height);
    }
    let _ = writeln!(
        out,
        ", max {:.0} fps, {:.1} s/run",
        setting.max_fps,
        setting.duration.as_secs_f64()
    );
    if setting.renderer == BenchRenderer::Ladybird {
        out.push_str(
            "Ladybird pages: motion = panning map, partial = streaming dashboard, text = \
             scrolling article.\n",
        );
    }
    out.push('\n');
    let _ = writeln!(
        out,
        "{:<8} {:<9} {:<8} {:>6} {:>7} {:>6} {:>7} {:>6} {:>8} {:>7} {:>9} {:>5} {:>9}",
        "workload",
        "transport",
        "strategy",
        "fps",
        "tgk ms",
        "p95",
        "rtt ms",
        "p95",
        "MB/s",
        "pixels",
        "scale",
        "CPU",
        "refine ms"
    );
    for run in runs {
        let stats = stats(run);
        let optional = |value: Option<Duration>| {
            value.map_or("-".to_owned(), |value| format!("{:.2}", millis(value)))
        };
        let _ = writeln!(
            out,
            "{:<8} {:<9} {:<8} {:>6.1} {:>7.2} {:>6.2} {:>7} {:>6} {:>8.1} {:>6.1}% {:>9} {:>5} {:>9}",
            run.spec.workload.name(),
            run.spec.transport.key(),
            run.spec.strategy.to_string(),
            stats.fps,
            millis(stats.engine_mean),
            millis(stats.engine_p95),
            optional(stats.rtt_p50),
            optional(stats.rtt_p95),
            stats.payload_per_second / 1e6,
            stats.pixel_share * 100.0,
            scale_text(&stats.scales),
            stats
                .terminal_cpu
                .map_or("-".to_owned(), |cpu| format!("{cpu:.0}%")),
            refinement_text(run.refinement),
        );
    }
    let _ = write!(
        out,
        "\nfps: frames accepted by the terminal per second. tgk ms: engine time per frame (mean / \
         p95).\nrtt ms: fence round-trip latency (median / p95). MB/s: pixel throughput read by \
         the terminal.\npixels: fraction of surface pixels sent per frame. scale: dominant \
         resolution scale.\n"
    );
    match &setting.process {
        Some(process) => {
            let _ = writeln!(
                out,
                "CPU: terminal process ({}, pid {}), % of one core.",
                process.name, process.pid
            );
        }
        None => out.push_str("CPU: unavailable (terminal is running remotely).\n"),
    }
    out.push_str(
        "refine ms: delay from last scaled frame to full resolution (sent / shown). Tiled runs \
         are unscaled.\n",
    );
    out
}

fn run_json(run: &Run) -> Json {
    let optional = |value: Option<Duration>| value.map_or(Json::Null, Json::milliseconds);
    let stats = stats(run);
    Json::object([
        ("workload", Json::from(run.spec.workload.name())),
        ("transport", Json::from(run.spec.transport.key())),
        ("strategy", Json::from(run.spec.strategy.to_string())),
        (
            "surface",
            Json::object([
                ("width", Json::from(run.surface.width)),
                ("height", Json::from(run.surface.height)),
            ]),
        ),
        ("seconds", Json::from(run.measured.as_secs_f64())),
        ("frames", Json::from(number_to_u64(stats.frames))),
        ("lost", Json::from(number_to_u64(stats.lost))),
        ("fps", Json::from(stats.fps)),
        ("tgk_ms_mean", Json::milliseconds(stats.engine_mean)),
        ("tgk_ms_p95", Json::milliseconds(stats.engine_p95)),
        ("rtt_ms_p50", optional(stats.rtt_p50)),
        ("rtt_ms_p95", optional(stats.rtt_p95)),
        (
            "payload_mb_per_s",
            Json::from(stats.payload_per_second / 1e6),
        ),
        (
            "written_mb_per_s",
            Json::from(stats.written_per_second / 1e6),
        ),
        ("pixel_share", Json::from(stats.pixel_share)),
        (
            "scales",
            Json::Array(
                stats
                    .scales
                    .iter()
                    .map(|&(scale, share)| {
                        Json::object([("scale", Json::from(scale)), ("share", Json::from(share))])
                    })
                    .collect(),
            ),
        ),
        ("tiled_share", Json::from(stats.tiled_share)),
        (
            "terminal_cpu_percent",
            stats.terminal_cpu.map_or(Json::Null, Json::from),
        ),
        (
            "refine_sent_ms",
            match run.refinement {
                Refinement::Refined { sent, .. } => Json::milliseconds(sent),
                Refinement::NotScaled | Refinement::Missing => Json::Null,
            },
        ),
        (
            "refine_shown_ms",
            match run.refinement {
                Refinement::Refined { shown, .. } => Json::milliseconds(shown),
                Refinement::NotScaled | Refinement::Missing => Json::Null,
            },
        ),
        ("refined", Json::from(run.refinement != Refinement::Missing)),
    ])
}

fn json_report(setting: &Setting, runs: &[Run]) -> Json {
    let (name, version) = &setting.terminal;
    Json::object([
        ("tg", Json::object([("version", env!("CARGO_PKG_VERSION"))])),
        (
            "terminal",
            Json::object([
                ("name", Json::from(name.as_str())),
                ("version", version.as_deref().map_or(Json::Null, Json::from)),
            ]),
        ),
        (
            "terminal_process",
            setting.process.as_ref().map_or(Json::Null, |process| {
                Json::object([
                    ("pid", Json::from(process.pid)),
                    ("name", Json::from(process.name.as_str())),
                ])
            }),
        ),
        ("renderer", Json::from(setting.renderer.to_string())),
        ("max_fps", Json::from(setting.max_fps)),
        ("duration_s", Json::from(setting.duration.as_secs_f64())),
        ("runs", Json::Array(runs.iter().map(run_json).collect())),
    ])
}

#[cfg(test)]
mod tests {
    use tgk_term::harness::{Harness, Profile};

    use super::*;
    use crate::cli::GlobalArgs;

    #[test]
    fn rejected_frames_count_as_lost() {
        // Over SSH, the terminal rejects every shared-memory frame. `tg bench` stops before
        // running that transport, so call the runner directly.
        let session = Harness::new(Profile::ghostty().over_ssh())
            .size(20, 6)
            .run(|| {
                let global = GlobalArgs::default().resolve(|_| None).expect("defaults");
                let setting = Setting {
                    renderer: BenchRenderer::Synthetic,
                    terminal: ("ghostty".to_owned(), None),
                    process: None,
                    max_fps: 60.0,
                    duration: Duration::from_millis(500),
                };
                let runner = Runner {
                    global: &global,
                    setting: &setting,
                };
                let spec = Spec {
                    workload: Workload::Motion,
                    transport: Transport::SharedMemory,
                    strategy: Strategy::Single,
                };
                let stats = stats(&runner.run(spec, (1, 1)).expect("the run finishes"));
                assert!(stats.frames > 0, "{stats:?}");
                assert_eq!(stats.lost, stats.frames, "{stats:?}");
                assert!(stats.fps < f64::EPSILON, "{stats:?}");
            })
            .expect("the session starts");
        let outcome = session.wait(Duration::from_secs(30)).expect("it ends");
        assert!(
            outcome.status.success(),
            "{}",
            String::from_utf8_lossy(&outcome.output)
        );
    }

    #[test]
    fn traces_of_runs_sit_beside_the_one_named() {
        let spec = Spec {
            workload: Workload::Partial,
            transport: Transport::SharedMemory,
            strategy: Strategy::Tiled,
        };
        assert_eq!(
            run_trace(Path::new("/tmp/bench.json"), 3, spec),
            PathBuf::from("/tmp/bench-3-partial-shm-tiled.json")
        );
        assert_eq!(
            run_trace(Path::new("trace"), 1, spec),
            PathBuf::from("trace-1-partial-shm-tiled")
        );
    }

    #[test]
    fn scales_and_refinement_read_well() {
        assert_eq!(scale_text(&[(1.0, 1.0)]), "1.00");
        assert_eq!(scale_text(&[(1.0, 0.08), (0.5, 0.92)]), "0.50 92%");
        assert_eq!(scale_text(&[]), "-");
        assert_eq!(
            refinement_text(Refinement::Refined {
                sent: Duration::from_millis(121),
                shown: Duration::from_millis(163),
            }),
            "121/163"
        );
        assert_eq!(refinement_text(Refinement::Missing), "> 1 s");
        assert_eq!(refinement_text(Refinement::NotScaled), "-");
    }
}
