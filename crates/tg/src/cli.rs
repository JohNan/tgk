//! Command-line parser for `tg` subcommands and global options.

mod global;
pub(crate) mod value;

use std::ffi::OsString;
use std::num::NonZeroU16;
use std::path::PathBuf;

use bpaf::parsers::NamedArg;
use bpaf::{Doc, OptionParser, Parser, ShellComp, construct, long, positional, pure, short};

pub(crate) use self::global::{EnvError, GlobalArgs, GlobalOptions};
use self::value::{
    BenchRenderer, ChartRenderer, CssSize, Fit, Keywords, Seconds, Wait, Workload, Zoom,
};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Cli {
    pub(crate) global: GlobalArgs,
    pub(crate) command: Command,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Command {
    Show(Show),
    Chart(Chart),
    Web(Web),
    Demo,
    Doctor(Doctor),
    Bench(Bench),
    Clear(Clear),
    Serve(Serve),
    Dev(Dev),
    Licenses,
    Runtime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Show {
    pub(crate) rows: Option<NonZeroU16>,
    pub(crate) cols: Option<NonZeroU16>,
    pub(crate) fit: Option<Fit>,
    pub(crate) viewport: Option<CssSize>,
    pub(crate) full_page: bool,
    pub(crate) wait: Option<Wait>,
    pub(crate) transparent: bool,
    pub(crate) placeholder: bool,
    pub(crate) output: Option<PathBuf>,
    pub(crate) sources: Vec<OsString>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Chart {
    pub(crate) rows: Option<NonZeroU16>,
    pub(crate) cols: Option<NonZeroU16>,
    pub(crate) viewport: Option<CssSize>,
    pub(crate) renderer: ChartRenderer,
    pub(crate) live: bool,
    pub(crate) interactive: bool,
    pub(crate) placeholder: bool,
    pub(crate) output: Option<PathBuf>,
    pub(crate) input: Option<ChartInput>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChartInput {
    Stdin,
    File(PathBuf),
}

impl From<OsString> for ChartInput {
    fn from(argument: OsString) -> Self {
        if argument == "-" {
            Self::Stdin
        } else {
            Self::File(argument.into())
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Web {
    pub(crate) viewport: Option<CssSize>,
    pub(crate) zoom: Option<Zoom>,
    pub(crate) no_toolbar: bool,
    pub(crate) output: Option<PathBuf>,
    pub(crate) url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Dev {
    pub(crate) list: bool,
    pub(crate) gallery: Option<Gallery>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Gallery {
    Motion,
    Input,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Doctor {
    pub(crate) json: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Bench {
    pub(crate) workload: Workload,
    pub(crate) renderer: BenchRenderer,
    pub(crate) duration: Option<Seconds>,
    pub(crate) json: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Clear {
    pub(crate) all: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Serve {
    pub(crate) cache: Option<PathBuf>,
}

pub(crate) fn options() -> OptionParser<Cli> {
    // bpaf requires named options to be evaluated before subcommands.
    let global = global::parser();
    let command = command();
    construct!(Cli { global, command })
        .to_options()
        .descr("Show images, web pages, and charts in the terminal")
        .footer(
            "Global options can be placed before or after a command. Run `tg COMMAND --help` for \
             command-specific options.",
        )
        .version(env!("CARGO_PKG_VERSION"))
        .fallback_to_usage()
}

// Custom usage lines avoid bpaf's trailing space on optionless commands and overly long option
// lists on `tg show`.
fn usage(command: &str, rest: &str) -> Doc {
    let mut doc = Doc::default();
    doc.emphasis("Usage");
    doc.text(": ");
    doc.literal(&format!("tg {command}"));
    if !rest.is_empty() {
        doc.text(" ");
        doc.text(rest);
    }
    doc
}

const GLOBAL_OPTIONS: &str = "Global options (see `tg --help`) also apply.";

fn command() -> impl Parser<Command> {
    let show = show()
        .map(Command::Show)
        .to_options()
        .descr("Display images, SVG, HTML files, or web pages inline in the terminal")
        .footer(GLOBAL_OPTIONS)
        .usage(usage("show", "[OPTIONS] SOURCE..."))
        .command("show");
    let chart = chart()
        .map(Command::Chart)
        .to_options()
        .descr("Render an Apache ECharts chart (static, live, or interactive)")
        .header(
            "Includes ECharts' word cloud and liquid fill custom series (set type: \"custom\" \
             with renderItem: \"wordCloud\" or \"liquidFill\").",
        )
        .footer(GLOBAL_OPTIONS)
        .command("chart");
    let web = web()
        .map(Command::Web)
        .to_options()
        .descr("Browse a web page fullscreen and interactively")
        .header(
            "Includes a toolbar with back, forward, reload, and an address bar. Press Ctrl-Q to \
             quit.",
        )
        .footer(GLOBAL_OPTIONS)
        .command("web");
    let demo = pure(Command::Demo)
        .to_options()
        .descr("Run a fullscreen showcase of animated charts")
        .header(
            "Advances automatically. Use ← and → to step through charts, Space to pause or \
             resume, and Ctrl-Q to quit.",
        )
        .footer(GLOBAL_OPTIONS)
        .usage(usage("demo", ""))
        .command("demo");
    let doctor = doctor()
        .map(Command::Doctor)
        .to_options()
        .descr("Check terminal capabilities and installation health")
        .footer(GLOBAL_OPTIONS)
        .command("doctor");
    let bench = bench()
        .map(Command::Bench)
        .to_options()
        .descr("Benchmark the graphics pipeline in this terminal")
        .footer(GLOBAL_OPTIONS)
        .command("bench");
    let clear = clear()
        .map(Command::Clear)
        .to_options()
        .descr("Remove images placed by tgk from the terminal")
        .footer(GLOBAL_OPTIONS)
        .command("clear");
    let serve = serve()
        .map(Command::Serve)
        .to_options()
        .descr("Render views over JSONL for a host app that draws to the terminal")
        .header(
            "Reads JSONL requests on stdin, writes events on stdout, and shares frames via \
             shared memory or inline PNG. Intended for host integrations like the Claude Code \
             plugin.",
        )
        .footer(GLOBAL_OPTIONS)
        .command("serve");
    // Internal development exhibits, kept out of help and shell completions.
    let dev = dev()
        .map(Command::Dev)
        .to_options()
        .descr("Development exhibits for testing motion and input")
        .header("Without a subcommand, use ← and → to cycle through all exhibits.")
        .footer(GLOBAL_OPTIONS)
        .command("dev")
        .hide();
    let licenses = long("licenses")
        .help("Print third-party and project licenses")
        .req_flag(Command::Licenses)
        .hide_usage();
    let runtime = long("runtime")
        .help("Print information about the Ladybird runtime")
        .req_flag(Command::Runtime)
        .hide_usage();
    construct!([
        show, chart, web, demo, doctor, bench, clear, serve, dev, licenses, runtime
    ])
}

fn show() -> impl Parser<Show> {
    let rows = rows();
    let cols = cols();
    let fit = argument::<Fit>(
        long("fit").help("How content fits the target area: contain, width, height, or none"),
        "MODE",
    )
    .optional();
    let viewport = viewport(PAGE_SIZE);
    let full_page = long("full-page")
        .help("Capture the entire scrollable page, not just the viewport")
        .switch();
    let wait = argument::<Wait>(
        long("wait")
            .help("When to capture a page: load, idle, a delay in seconds, or a CSS selector"),
        "WHEN",
    )
    .optional();
    let transparent = long("transparent")
        .help("Render pages with a transparent background (renders twice)")
        .switch();
    let placeholder = placeholder();
    let output = output();
    let sources = positional::<OsString>("SOURCE")
        .help("Image, SVG, or HTML file, URL, or hostname like example.com")
        .complete_shell(FILE)
        .some("provide at least one SOURCE (image, SVG, or HTML file, URL, or hostname)");
    construct!(Show {
        rows,
        cols,
        fit,
        viewport,
        full_page,
        wait,
        transparent,
        placeholder,
        output,
        sources,
    })
}

fn chart() -> impl Parser<Chart> {
    let rows = rows();
    let cols = cols();
    let viewport = viewport("Chart size in CSS pixels (WIDTHxHEIGHT, e.g. 1280x720)");
    let renderer = argument::<ChartRenderer>(
        long("renderer").help("ECharts renderer: canvas or svg"),
        "NAME",
    )
    .fallback(ChartRenderer::Canvas)
    .display_fallback();
    let live = long("live")
        .help("Stream JSONL updates from stdin until EOF")
        .switch();
    let interactive = short('i')
        .long("interactive")
        .help("Run fullscreen with mouse and keyboard interaction")
        .switch();
    let placeholder = placeholder();
    let output = output();
    let input = positional::<OsString>("FILE")
        .help("Chart option as JSON or ECharts-style JavaScript (use - to read stdin)")
        .complete_shell(FILE)
        .optional()
        .map(|input| input.map(ChartInput::from));
    construct!(Chart {
        rows,
        cols,
        viewport,
        renderer,
        live,
        interactive,
        placeholder,
        output,
        input,
    })
}

fn web() -> impl Parser<Web> {
    let viewport = viewport(PAGE_SIZE);
    let zoom = long("zoom")
        .help("Page zoom factor, from 0.3 to 5")
        .argument::<Zoom>("FACTOR")
        .optional();
    let no_toolbar = long("no-toolbar")
        .help("Hide the toolbar and give the full screen to the page")
        .switch();
    let output = output();
    let url = positional::<String>("URL")
        .help("URL, hostname, or local HTML file to open")
        .complete_shell(FILE);
    construct!(Web {
        viewport,
        zoom,
        no_toolbar,
        output,
        url,
    })
}

fn dev() -> impl Parser<Dev> {
    let list = long("list").help("List available galleries").switch();
    let motion = pure(Gallery::Motion)
        .to_options()
        .descr("Fullscreen motion tests: synthetic workloads, a pannable map, and a streaming dashboard")
        .footer(GLOBAL_OPTIONS)
        .usage(usage("dev motion", ""))
        .command("motion");
    let input = pure(Gallery::Input)
        .to_options()
        .descr("Interactive tester for keyboard, pointer, wheel, and paste events")
        .footer(GLOBAL_OPTIONS)
        .usage(usage("dev input", ""))
        .command("input");
    let gallery = construct!([motion, input]).optional();
    construct!(Dev { list, gallery })
}

fn doctor() -> impl Parser<Doctor> {
    let json = long("json").help("Print the report as JSON").switch();
    construct!(Doctor { json })
}

fn bench() -> impl Parser<Bench> {
    let workload = argument::<Workload>(
        long("workload").help("Workload to run: all, motion, partial, or text"),
        "NAME",
    )
    .fallback(Workload::All)
    .display_fallback();
    let renderer = argument::<BenchRenderer>(
        long("renderer").help("Frame source: synthetic or ladybird"),
        "NAME",
    )
    .fallback(BenchRenderer::Synthetic)
    .display_fallback();
    let duration = long("duration")
        .help("Measurement duration per run in seconds")
        .argument::<Seconds>("SECONDS")
        .optional();
    let json = long("json").help("Print results as JSON").switch();
    construct!(Bench {
        workload,
        renderer,
        duration,
        json,
    })
}

fn serve() -> impl Parser<Serve> {
    let cache = long("cache")
        .help("Directory for cached view posters (defaults to tgk's cache directory)")
        .argument::<PathBuf>("DIR")
        .complete_shell(ShellComp::Dir { mask: None })
        .optional();
    construct!(Serve { cache })
}

fn clear() -> impl Parser<Clear> {
    let all = long("all")
        .help("Remove all images on screen, not just tgk's")
        .switch();
    construct!(Clear { all })
}

fn rows() -> impl Parser<Option<NonZeroU16>> {
    long("rows")
        .help("Height in terminal rows")
        .argument::<String>("ROWS")
        .parse(cells("rows"))
        .optional()
}

fn cols() -> impl Parser<Option<NonZeroU16>> {
    long("cols")
        .help("Width in terminal columns")
        .argument::<String>("COLS")
        .parse(cells("columns"))
        .optional()
}

const PAGE_SIZE: &str = "Page viewport in CSS pixels (WIDTHxHEIGHT, e.g. 1280x800)";

fn viewport(help: &'static str) -> impl Parser<Option<CssSize>> {
    long("viewport")
        .help(help)
        .argument::<CssSize>("SIZE")
        .optional()
}

fn placeholder() -> impl Parser<bool> {
    long("placeholder")
        .help("Use Unicode placeholders (for tmux and apps that redraw the screen)")
        .switch()
}

fn output() -> impl Parser<Option<PathBuf>> {
    short('o')
        .long("output")
        .help("Save a PNG to FILE instead of drawing in the terminal")
        .argument::<PathBuf>("FILE")
        .complete_shell(ShellComp::File {
            mask: Some("*.png"),
        })
        .optional()
}

fn argument<T: Keywords + 'static>(option: NamedArg, metavar: &'static str) -> impl Parser<T> {
    option
        .argument::<String>(metavar)
        .complete(|typed| {
            T::KEYWORDS
                .iter()
                .filter(|keyword| keyword.starts_with(typed.as_str()))
                .map(|&keyword| (keyword, None))
                .collect()
        })
        .parse(|text| text.parse::<T>())
}

// Workaround for bpaf 0.9.29: `ShellComp::File { mask: None }` omits the trailing newline in bash
// completions, fusing it into the next option and breaking both file and option completion.
const FILE: ShellComp = ShellComp::Raw {
    bash: "local cur prev words cword ; _init_completion || return ; _filedir",
    zsh: "_files",
    fish: "",
    elvish: "",
};

fn cells(unit: &'static str) -> impl Fn(String) -> Result<NonZeroU16, String> {
    move |text| {
        text.parse()
            .map_err(|_| format!("expected a whole number of {unit} from 1 to 65535"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::value::{ColorCorrection, DynamicResolution, Preference, Theme, Transport};

    fn parse(args: &[&str]) -> Result<Cli, String> {
        options()
            .run_inner(args)
            .map_err(bpaf::ParseFailure::unwrap_stderr)
    }

    fn command(args: &[&str]) -> Command {
        parse(args).unwrap().command
    }

    fn count(n: u16) -> Option<NonZeroU16> {
        NonZeroU16::new(n)
    }

    #[test]
    fn options_are_well_formed() {
        options().check_invariants(false);
    }

    #[test]
    fn every_command_has_help() {
        let help = |args: &[&str]| {
            options()
                .run_inner(bpaf::Args::from(args).set_name("tg"))
                .unwrap_err()
                .unwrap_stdout()
        };
        for command in [
            &["show"][..],
            &["chart"],
            &["web"],
            &["demo"],
            &["dev"],
            &["dev", "motion"],
            &["dev", "input"],
            &["doctor"],
            &["bench"],
            &["clear"],
            &["serve"],
        ] {
            let text = help(&[command, &["--help"]].concat());
            assert!(text.contains(GLOBAL_OPTIONS), "{command:?}:\n{text}");
            let usage = format!("Usage: tg {}", command.join(" "));
            assert!(
                text.lines().any(|line| line.starts_with(&usage)),
                "{command:?}:\n{text}"
            );
            assert!(
                !text.lines().any(|line| line.ends_with(' ')),
                "{command:?}:\n{text}"
            );
        }
        assert!(help(&["show", "--help"]).contains("Usage: tg show [OPTIONS] SOURCE..."));
    }

    #[test]
    fn show_with_every_option() {
        let parsed = command(&[
            "show",
            "--rows",
            "20",
            "--cols",
            "80",
            "--fit",
            "width",
            "--viewport",
            "1280x800",
            "--full-page",
            "--wait",
            "#chart",
            "--transparent",
            "--placeholder",
            "--output",
            "out.png",
            "page.html",
            "https://example.com",
        ]);
        assert_eq!(
            parsed,
            Command::Show(Show {
                rows: count(20),
                cols: count(80),
                fit: Some(Fit::Width),
                viewport: Some("1280x800".parse().unwrap()),
                full_page: true,
                wait: Some(Wait::Selector("#chart".into())),
                transparent: true,
                placeholder: true,
                output: Some("out.png".into()),
                sources: vec!["page.html".into(), "https://example.com".into()],
            })
        );
        let Command::Show(short_out) = command(&["show", "-o", "out.png", "photo.jpg"]) else {
            panic!("not show");
        };
        assert_eq!(short_out.output, Some("out.png".into()));
    }

    #[test]
    fn show_defaults() {
        let Command::Show(show) = command(&["show", "photo.jpg"]) else {
            panic!("not show");
        };
        assert_eq!(show.sources, ["photo.jpg"]);
        assert_eq!(
            (show.rows, show.fit, show.wait, show.output),
            (None, None, None, None)
        );
        assert!(!show.full_page && !show.transparent && !show.placeholder);
    }

    #[test]
    fn chart() {
        assert_eq!(
            command(&["chart"]),
            Command::Chart(Chart {
                rows: None,
                cols: None,
                viewport: None,
                renderer: ChartRenderer::Canvas,
                live: false,
                interactive: false,
                placeholder: false,
                output: None,
                input: None,
            })
        );
        assert_eq!(
            command(&[
                "chart",
                "--rows=12",
                "--cols=40",
                "--viewport=800x600",
                "--renderer=svg",
                "--live",
                "--interactive",
                "--placeholder",
                "--output",
                "c.png",
                "line.json"
            ]),
            Command::Chart(Chart {
                rows: count(12),
                cols: count(40),
                viewport: Some("800x600".parse().unwrap()),
                renderer: ChartRenderer::Svg,
                live: true,
                interactive: true,
                placeholder: true,
                output: Some("c.png".into()),
                input: Some(ChartInput::File("line.json".into())),
            })
        );
        let Command::Chart(short_flags) = command(&["chart", "-i", "-o", "c.png", "line.json"])
        else {
            panic!("not chart");
        };
        assert!(short_flags.interactive);
        assert_eq!(short_flags.output, Some("c.png".into()));
        let Command::Chart(chart) = command(&["chart", "-"]) else {
            panic!("not chart");
        };
        assert_eq!(chart.input, Some(ChartInput::Stdin));
    }

    #[test]
    fn web() {
        assert_eq!(
            command(&[
                "web",
                "--viewport",
                "800x600",
                "--zoom",
                "1.5",
                "--no-toolbar",
                "--output",
                "page.png",
                "example.com"
            ]),
            Command::Web(Web {
                viewport: Some("800x600".parse().unwrap()),
                zoom: Some("1.5".parse().unwrap()),
                no_toolbar: true,
                output: Some("page.png".into()),
                url: "example.com".into(),
            })
        );
        let Command::Web(short_out) = command(&["web", "-o", "page.png", "example.com"]) else {
            panic!("not web");
        };
        assert_eq!(short_out.output, Some("page.png".into()));
    }

    #[test]
    fn demo_and_dev() {
        assert_eq!(command(&["demo"]), Command::Demo);
        assert!(parse(&["demo", "charts"]).is_err());
        let dev = |args: &[&str]| match command(args) {
            Command::Dev(dev) => dev,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            dev(&["dev"]),
            Dev {
                list: false,
                gallery: None
            }
        );
        assert_eq!(
            dev(&["dev", "--list"]),
            Dev {
                list: true,
                gallery: None
            }
        );
        assert_eq!(dev(&["dev", "motion"]).gallery, Some(Gallery::Motion));
        assert_eq!(dev(&["dev", "input"]).gallery, Some(Gallery::Input));
        assert!(dev(&["dev", "--list", "motion"]).list);
    }

    #[test]
    fn doctor_bench_and_clear() {
        assert_eq!(
            command(&["doctor", "--json"]),
            Command::Doctor(Doctor { json: true })
        );
        assert_eq!(
            command(&["bench"]),
            Command::Bench(Bench {
                workload: Workload::All,
                renderer: BenchRenderer::Synthetic,
                duration: None,
                json: false,
            })
        );
        let Command::Bench(bench) = command(&[
            "bench",
            "--workload",
            "motion",
            "--renderer",
            "ladybird",
            "--duration",
            "2.5",
            "--json",
        ]) else {
            panic!("not bench");
        };
        assert_eq!(bench.workload, Workload::Motion);
        assert_eq!(bench.renderer, BenchRenderer::Ladybird);
        assert_eq!(bench.duration, Some("2.5".parse().unwrap()));
        assert!(bench.json);
        assert_eq!(
            command(&["clear", "--all"]),
            Command::Clear(Clear { all: true })
        );
    }

    #[test]
    fn global_options_go_before_or_after_the_command() {
        let expected = GlobalArgs {
            transport: Some(Transport::Inline),
            theme: Some(Theme::Dark),
            no_mouse: true,
            verbosity: 2,
            ..GlobalArgs::default()
        };
        for args in [
            &[
                "-vv",
                "--transport",
                "inline",
                "--theme",
                "dark",
                "--no-mouse",
                "doctor",
            ][..],
            &[
                "doctor",
                "-v",
                "--transport=inline",
                "--no-mouse",
                "--theme=dark",
                "-v",
            ],
            &[
                "--no-mouse",
                "-v",
                "doctor",
                "--theme",
                "dark",
                "--verbose",
                "--transport",
                "inline",
            ],
        ] {
            assert_eq!(parse(args).unwrap().global, expected, "{args:?}");
        }
        let all = parse(&[
            "--max-fps",
            "30",
            "--dynamic-resolution",
            "on",
            "--min-scale",
            "0.5",
            "--prefer",
            "sharpness",
            "--scale",
            "2",
            "--log",
            "tg.log",
            "doctor",
        ])
        .unwrap()
        .global;
        assert_eq!(all.max_fps, Some("30".parse().unwrap()));
        assert_eq!(all.min_scale, Some("0.5".parse().unwrap()));
        assert_eq!(all.scale, Some("2".parse().unwrap()));
        assert_eq!(all.log_file, Some("tg.log".into()));
    }

    #[test]
    fn usage_errors() {
        for args in [
            &["frobnicate"][..],
            &["--bogus", "doctor"],
            &["show"],
            &["web"],
            &["doctor", "extra"],
            &["clear", "--all", "--all"],
            &["--transport", "inline", "--transport", "shm", "doctor"],
        ] {
            assert!(parse(args).is_err(), "{args:?} should be rejected");
        }
    }

    #[test]
    fn invalid_values_say_what_was_expected() {
        let error = |args: &[&str]| parse(args).unwrap_err();
        assert_eq!(
            error(&["show", "--rows", "0", "x"]),
            "couldn't parse `0`: expected a whole number of rows from 1 to 65535"
        );
        assert_eq!(
            error(&["show", "--cols", "wide", "x"]),
            "couldn't parse `wide`: expected a whole number of columns from 1 to 65535"
        );
        assert_eq!(
            error(&["--transport", "pigeon", "doctor"]),
            "couldn't parse `pigeon`: expected auto, shm, file, or inline"
        );
        assert_eq!(
            error(&["web", "--zoom", "9", "x"]),
            "couldn't parse `9`: expected a zoom factor from 0.3 to 5, e.g. 1.5"
        );
        assert_eq!(
            error(&["show"]),
            "provide at least one SOURCE (image, SVG, or HTML file, URL, or hostname)"
        );
    }

    fn completions(args: &[&str]) -> String {
        options()
            .run_inner(bpaf::Args::from(args).set_comp(0))
            .unwrap_err()
            .unwrap_stdout()
    }

    fn offered(args: &[&str]) -> Vec<String> {
        completions(args)
            .lines()
            .take_while(|line| !line.is_empty())
            .filter_map(|line| line.split('\t').next())
            .filter(|word| !word.is_empty())
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn the_shell_completes_commands_and_options() {
        assert_eq!(completions(&["de"]), "demo");
        assert_eq!(completions(&["dev", "mo"]), "motion");
        assert_eq!(completions(&["--no-m"]), "--no-mouse");
        assert_eq!(completions(&["show", "--full"]), "--full-page");
        assert_eq!(offered(&["dev", ""]), ["--list", "motion", "input"]);
        // Hidden `dev` command must not appear in completions.
        assert!(!offered(&[""]).contains(&"dev".to_owned()));
    }

    #[test]
    fn the_shell_completes_keywords() {
        for (args, keywords) in [
            (&["--transport", ""][..], Transport::KEYWORDS),
            (&["--dynamic-resolution", ""], DynamicResolution::KEYWORDS),
            (&["--prefer", ""], Preference::KEYWORDS),
            (&["--theme", ""], Theme::KEYWORDS),
            (&["--color-correction", ""], ColorCorrection::KEYWORDS),
            (&["show", "--fit", ""], Fit::KEYWORDS),
            (&["show", "--wait", ""], Wait::KEYWORDS),
            (&["chart", "--renderer", ""], ChartRenderer::KEYWORDS),
            (&["bench", "--workload", ""], Workload::KEYWORDS),
            (&["bench", "--renderer", ""], BenchRenderer::KEYWORDS),
        ] {
            assert_eq!(offered(args), keywords, "{args:?}");
        }
        assert_eq!(completions(&["--transport", "sh"]), "shm");
        assert_eq!(completions(&["--transport=i"]), "--transport=inline");
        assert_eq!(offered(&["--prefer", "s"]), ["smoothness", "sharpness"]);
        assert_eq!(offered(&["show", "--fit", "x"]), Vec::<String>::new());
    }

    #[test]
    fn the_shell_completes_file_names() {
        let file = format!("\n{FILE:?}\n");
        for args in [
            &["show", ""][..],
            &["show", "page.html", ""],
            &["chart", ""],
            &["web", ""],
            &["--log", ""],
        ] {
            assert!(completions(args).ends_with(&file), "{args:?}");
        }
        assert_eq!(
            completions(&["show", "--output", ""]),
            "\nFile { mask: Some(\"*.png\") }\n"
        );
        // Verify bash file completion stays on its own line before COMPREPLY options.
        let bash = options()
            .run_inner(bpaf::Args::from(&["show", ""][..]).set_comp(8))
            .unwrap_err()
            .unwrap_stdout();
        assert!(
            bash.starts_with(
                "local cur prev words cword ; _init_completion || return ; _filedir\n\
                 COMPREPLY+=('--rows=ROWS "
            ),
            "{bash}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_are_accepted() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStringExt;

        let name = OsString::from_vec(vec![b'p', 0xff, b'.', b'p', b'n', b'g']);
        let args = [OsStr::new("show"), &name];
        let Command::Show(show) = options().run_inner(&args[..]).unwrap().command else {
            panic!("not show");
        };
        assert_eq!(show.sources, [name]);
    }
}
