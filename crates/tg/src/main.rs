//! `tg`, the command-line tool for tgk.
//!
//! `tg` builds on the public `tgk` library API to render images, web pages, and charts in the
//! terminal. It handles argument parsing, `TGK_*` environment variables, and subcommands:
//! `show`, `chart`, `web`, `demo`, `doctor`, `bench`, `clear`, `serve`, hidden `dev`, and the
//! top-level `--licenses` and `--runtime` flags.

#![forbid(unsafe_code)]

mod bench;
mod chart;
mod clear;
mod cli;
mod demo;
mod doctor;
#[cfg(test)]
mod examples;
mod ladybird;
mod licenses;
mod pages;
mod runtime;
mod serve;
mod session;
mod show;
mod web;

use std::fmt;
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;

use bpaf::{Args, ParseFailure};
use tgk::ladybird::{CaptureError, LadybirdError};

use crate::cli::{Cli, Command, EnvError};

// Exit codes: 1 runtime error, 2 usage/env error, 3 missing terminal capability,
// 4 missing/incompatible renderer, 130 Ctrl-C (SIGINT).
const FAILURE: u8 = 1;
const USAGE: u8 = 2;
const CAPABILITY: u8 = 3;
const RENDERER: u8 = 4;
const INTERRUPTED: u8 = 130;

const TEXT_WIDTH: usize = 100;

fn main() -> ExitCode {
    let cli = match cli::options().run_inner(Args::current_args()) {
        Ok(cli) => cli,
        Err(failure) => {
            failure.print_message(TEXT_WIDTH);
            return match failure {
                // `--help` and `--version` exit through Stdout.
                ParseFailure::Stdout(..) | ParseFailure::Completion(_) => ExitCode::SUCCESS,
                ParseFailure::Stderr(_) => ExitCode::from(USAGE),
            };
        }
    };
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // Stay silent on user interruption, matching standard signal behavior.
            if !error.is_interruption() {
                eprintln!("Error: {error}");
            }
            ExitCode::from(error.status())
        }
    }
}

fn run(cli: Cli) -> Result<(), Error> {
    // Treat invalid `TGK_*` environment variables as usage errors regardless of command.
    let global = cli
        .global
        .resolve(|name| std::env::var_os(name))
        .map_err(Error::Environment)?;
    session::start_log(&global)?;
    match &cli.command {
        Command::Doctor(doctor) => doctor::run(doctor, &global),
        Command::Show(show) => show::run(show, &global),
        Command::Chart(chart) => chart::run(chart, &global),
        Command::Bench(bench) => bench::run(bench, &global),
        Command::Demo => demo::run(&global),
        Command::Clear(clear) => clear::run(clear, &global),
        Command::Web(web) => web::run(web, &global),
        Command::Serve(serve) => serve::run(serve, &global),
        Command::Dev(dev) => demo::dev(dev, &global),
        Command::Licenses => licenses::run(),
        Command::Runtime => runtime::run(&global),
    }
}

/// Writes `text` to stdout, treating a closed pipe (e.g. `| head`) as success.
pub(crate) fn print(text: &str) -> Result<(), Error> {
    match io::stdout().lock().write_all(text.as_bytes()) {
        Err(error) if error.kind() != io::ErrorKind::BrokenPipe => Err(Error::Output(error)),
        _ => Ok(()),
    }
}

/// Rejects the first option in `options` that is set, reporting a conflict with `with`.
pub(crate) fn takes_none(
    with: &'static str,
    reason: &'static str,
    options: &[(&'static str, bool)],
) -> Result<(), Error> {
    match options.iter().find(|&&(_, given)| given) {
        Some(&(option, _)) => Err(Error::Conflict {
            with,
            reason,
            option,
        }),
        None => Ok(()),
    }
}

/// Rejects terminal-only options when `--output` is set.
pub(crate) fn output_takes_none(options: &[(&'static str, bool)]) -> Result<(), Error> {
    takes_none(
        "--output",
        "writes to a PNG file instead of the terminal",
        options,
    )
}

#[derive(Debug)]
enum Error {
    Environment(EnvError),
    Terminal(tgk::term::OpenError),
    Restore(io::Error),
    Output(io::Error),
    Log {
        path: PathBuf,
        source: io::Error,
    },
    App(tgk::AppError),
    Transport {
        transport: tgk::Transport,
        reason: String,
    },
    NotTheTerminal,
    Usage(&'static str),
    Conflict {
        with: &'static str,
        reason: &'static str,
        option: &'static str,
    },
    Address(String),
    Ladybird(LadybirdError),
    Capture(CaptureError),
    Decode {
        path: PathBuf,
        source: LadybirdError,
    },
    OutputFile {
        path: PathBuf,
        source: io::Error,
    },
    Input {
        what: String,
        source: io::Error,
    },
    Chart(String),
    Image(tgk::ImageError),
}

impl Error {
    fn is_interruption(&self) -> bool {
        matches!(
            self,
            Self::App(tgk::AppError::Interrupted(
                tgk::Exit::Quit | tgk::Exit::Signal(_)
            ))
        )
    }

    fn status(&self) -> u8 {
        if self.ladybird_unavailable() {
            return RENDERER;
        }
        match self {
            Self::Environment(_) | Self::Usage(_) | Self::Conflict { .. } | Self::Address(_) => {
                USAGE
            }
            Self::Transport { .. }
            | Self::App(
                tgk::AppError::NoGraphics
                | tgk::AppError::NoPassthrough
                | tgk::AppError::NoCellSize,
            ) => CAPABILITY,
            Self::App(tgk::AppError::Interrupted(tgk::Exit::Quit)) => INTERRUPTED,
            // Match shell convention (128 + signal number).
            Self::App(tgk::AppError::Interrupted(tgk::Exit::Signal(signal))) => {
                u8::try_from(128 + signal.number()).unwrap_or(FAILURE)
            }
            Self::Terminal(_)
            | Self::Restore(_)
            | Self::Output(_)
            | Self::Log { .. }
            | Self::App(_)
            | Self::NotTheTerminal
            | Self::Ladybird(_)
            | Self::Capture(_)
            | Self::Decode { .. }
            | Self::OutputFile { .. }
            | Self::Input { .. }
            | Self::Chart(_)
            | Self::Image(_) => FAILURE,
        }
    }

    // Walk the full error chain so a missing or incompatible Ladybird host always exits with 4,
    // no matter how deeply it is wrapped.
    fn ladybird_unavailable(&self) -> bool {
        let error: &(dyn std::error::Error + 'static) = self;
        std::iter::successors(Some(error), |error| error.source())
            .filter_map(|error| error.downcast_ref::<LadybirdError>())
            .any(LadybirdError::is_unavailable)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Environment(error) => error.fmt(f),
            Self::Terminal(error) => error.fmt(f),
            Self::Restore(error) => write!(f, "couldn't restore terminal settings: {error}"),
            Self::Output(error) => write!(f, "couldn't write output: {error}"),
            Self::Log { path, source } => {
                write!(f, "couldn't open log file {}: {source}", path.display())
            }
            Self::App(error) => error.fmt(f),
            Self::Transport { transport, reason } => write!(
                f,
                "terminal rejected {transport} transport: {reason} (run `tg doctor` to see what \
                 works)"
            ),
            Self::NotTheTerminal => {
                f.write_str("stdout is not a terminal; run tg directly without redirecting output")
            }
            Self::Usage(problem) => f.write_str(problem),
            Self::Conflict {
                with,
                reason,
                option,
            } => write!(f, "{option} can't be used with {with} ({reason})"),
            Self::Address(text) => write!(
                f,
                "invalid address {text:?}; pass a URL, file path, or hostname like example.com"
            ),
            Self::Ladybird(error) => error.fmt(f),
            Self::Capture(error) => error.fmt(f),
            Self::Decode { path, source } => write!(f, "{}: {source}", path.display()),
            Self::OutputFile { path, source } => {
                write!(f, "couldn't write {}: {source}", path.display())
            }
            Self::Input { what, source } => write!(f, "couldn't read {what}: {source}"),
            Self::Chart(problem) => f.write_str(problem),
            Self::Image(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Environment(error) => Some(error),
            Self::Terminal(error) => Some(error),
            Self::Restore(error) | Self::Output(error) | Self::Log { source: error, .. } => {
                Some(error)
            }
            Self::App(error) => Some(error),
            Self::Image(error) => Some(error),
            Self::Ladybird(error) | Self::Decode { source: error, .. } => Some(error),
            Self::Capture(error) => Some(error),
            Self::OutputFile { source, .. } | Self::Input { source, .. } => Some(source),
            Self::Transport { .. }
            | Self::NotTheTerminal
            | Self::Usage(_)
            | Self::Conflict { .. }
            | Self::Address(_)
            | Self::Chart(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interruptions_exit_as_the_shell_reports_a_signal() {
        let interrupted = |exit| Error::App(tgk::AppError::Interrupted(exit));
        let quit = interrupted(tgk::Exit::Quit);
        assert_eq!((quit.status(), quit.is_interruption()), (130, true));
        let terminated = interrupted(tgk::Exit::Signal(tgk::term::Signal::Terminate));
        assert_eq!(
            (terminated.status(), terminated.is_interruption()),
            (143, true)
        );
        let hung_up = interrupted(tgk::Exit::Signal(tgk::term::Signal::Hangup));
        assert_eq!(hung_up.status(), 129);
        // Closed terminal input is a runtime failure, not a quiet interruption.
        let gone = interrupted(tgk::Exit::InputEnded);
        assert_eq!((gone.status(), gone.is_interruption()), (1, false));
    }

    #[test]
    fn missing_capabilities_and_renderers_have_their_own_statuses() {
        assert_eq!(Error::App(tgk::AppError::NoGraphics).status(), 3);
        assert_eq!(Error::App(tgk::AppError::NoPassthrough).status(), 3);
        assert_eq!(Error::App(tgk::AppError::NoCellSize).status(), 3);
        let missing = LadybirdError::Missing {
            path: "/nowhere".into(),
        };
        assert_eq!(Error::Ladybird(missing).status(), 4);
        assert_eq!(Error::Ladybird(LadybirdError::Stopped).status(), 1);
        let late = || {
            tgk::RendererError::Failed(Box::new(LadybirdError::NoHello {
                path: "/host".into(),
            }))
        };
        assert_eq!(Error::App(tgk::AppError::Renderer(late())).status(), 4);
        assert_eq!(Error::Capture(CaptureError::Renderer(late())).status(), 4);
        assert_eq!(Error::Usage("").status(), 2);
        let conflict = takes_none(
            "--all",
            "covers everything",
            &[("--some", false), ("--one", true)],
        );
        let conflict = conflict.unwrap_err();
        assert_eq!(conflict.status(), 2);
        assert_eq!(
            conflict.to_string(),
            "--one can't be used with --all (covers everything)"
        );
        assert!(takes_none("--all", "covers everything", &[("--some", false)]).is_ok());
        assert_eq!(Error::App(tgk::AppError::NoAnswer).status(), 1);
    }
}
