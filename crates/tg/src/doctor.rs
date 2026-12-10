//! `tg doctor`: checks terminal capabilities and Ladybird host health.

use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::sync::mpsc;

use supports_color::Stream;
use tgk::ColorCorrection;
use tgk::json::Json;
use tgk::ladybird::runtime;
use tgk::ladybird::{HostInfo, LadybirdError};
use tgk::term::{self, Capabilities, Options, TermEvent, Terminal, Tone};

use crate::Error;
use crate::cli::{Doctor, GlobalOptions};
use crate::{ladybird, session};

const LADYBIRD_USE: &str = "needed for web pages, charts, and non-PNG images";

pub(crate) fn run(doctor: &Doctor, global: &GlobalOptions) -> Result<(), Error> {
    let options = ladybird::options(global);
    let host = std::thread::spawn(move || options.check());
    let capabilities = probe()?;
    let host = host.join().unwrap_or(Err(LadybirdError::Stopped));
    let report = Report {
        capabilities,
        host,
        correction: session::color_correction(global),
    };
    let report = if doctor.json {
        let mut report = report.json().pretty();
        report.push('\n');
        report
    } else {
        let mut text = format!("tg {}\n\n", env!("CARGO_PKG_VERSION"));
        let lines = report.lines();
        if takes_color() {
            paint(&lines, &mut text);
        } else {
            let _ = write!(text, "{lines}");
        }
        text
    };
    // Write after the terminal is restored so output behaves like normal stdout.
    io::stdout()
        .lock()
        .write_all(report.as_bytes())
        .map_err(Error::Output)
}

// Match bpaf's color decision: colorize only when both stdout and stderr support color.
fn takes_color() -> bool {
    supports_color::on(Stream::Stdout).is_some() && supports_color::on(Stream::Stderr).is_some()
}

// Style using bpaf's bright palette: yellow labels, green OK/commands, red errors.
fn paint(report: &term::Report, out: &mut String) {
    for (tone, text) in report.pieces() {
        let color = match tone {
            Tone::Label => 33,
            Tone::Good | Tone::Command => 32,
            Tone::Bad => 31,
            _ => {
                out.push_str(text);
                continue;
            }
        };
        let _ = write!(out, "\x1b[1m\x1b[{color}m{text}\x1b[39m\x1b[0m");
    }
}

fn probe() -> Result<Capabilities, Error> {
    let (events, _received) = mpsc::channel::<TermEvent>();
    let terminal = Terminal::open(Options::default(), events).map_err(Error::Terminal)?;
    let capabilities = terminal.capabilities().clone();
    terminal.close().map_err(Error::Restore)?;
    Ok(capabilities)
}

struct Report {
    capabilities: Capabilities,
    host: Result<HostInfo, LadybirdError>,
    correction: ColorCorrection,
}

impl Report {
    fn lines(&self) -> term::Report {
        let mut report = self.capabilities.report();
        match &self.host {
            Ok(host) => {
                report.plain_line("Ladybird", &describe(host));
                report.plain_line("", &host.location.path.display().to_string());
            }
            Err(error) => report.line(
                "Ladybird",
                [
                    (Tone::Bad, error.to_string()),
                    (Tone::Plain, format!("; {LADYBIRD_USE}")),
                ],
            ),
        }
        report.plain_line("Color correction", &self.color_text());
        report
    }

    fn color_text(&self) -> String {
        let resolved = self.correction.resolve(&self.capabilities);
        match (self.correction, resolved) {
            (ColorCorrection::Auto, ColorCorrection::DisplayP3) => {
                "Display P3 (auto-enabled for Ghostty on macOS)".into()
            }
            (ColorCorrection::Auto, _) => "none (sRGB)".into(),
            (_, ColorCorrection::DisplayP3) => "Display P3 (forced)".into(),
            _ => "none (disabled)".into(),
        }
    }

    fn json(&self) -> Json {
        let ladybird = match &self.host {
            Ok(host) => Json::object([
                ("available", Json::from(true)),
                ("host", Json::from(host.location.path.display().to_string())),
                ("origin", Json::from(host.location.origin.to_string())),
                ("host_version", Json::from(host.host_version.as_str())),
                (
                    "ladybird_revision",
                    Json::from(host.ladybird_revision.as_str()),
                ),
                ("protocol", Json::from(host.protocol.to_string())),
                (
                    "started_ms",
                    Json::from(u64::try_from(host.started_in.as_millis()).unwrap_or(u64::MAX)),
                ),
            ]),
            Err(error) => Json::object([
                ("available", Json::from(false)),
                ("reason", Json::from(error.to_string())),
            ]),
        };
        let resolved = self.correction.resolve(&self.capabilities);
        Json::object([
            ("tg", Json::object([("version", env!("CARGO_PKG_VERSION"))])),
            ("capabilities", self.capabilities.to_json()),
            ("ladybird", ladybird),
            (
                "color_correction",
                Json::object([
                    ("asked", Json::from(keyword(self.correction))),
                    ("in_effect", Json::from(keyword(resolved))),
                ]),
            ),
        ])
    }
}

/// Formats a one-line summary of the Ladybird host for `tg doctor` and `tg --runtime`.
// Note: release smoke tests grep `tg --runtime` output for `(bundled runtime `.
pub(crate) fn describe(host: &HostInfo) -> String {
    format!(
        "host {} ({}), Ladybird {}, protocol {}, started in {} ms",
        host.host_version,
        host.location.origin,
        runtime::short_revision(&host.ladybird_revision),
        host.protocol,
        host.started_in.as_millis(),
    )
}

fn keyword(correction: ColorCorrection) -> &'static str {
    match correction {
        ColorCorrection::Auto => "auto",
        ColorCorrection::DisplayP3 => "p3",
        _ => "off",
    }
}
