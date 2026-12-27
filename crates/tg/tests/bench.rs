//! Integration tests for `tg bench` against scripted terminal profiles.
//!
//! Scripted terminals reply immediately, so these tests exercise the rendering and transport
//! pipeline (and Ladybird when available; Ladybird tests skip if no host is present).

mod common;

use std::time::Duration;

use common::host_found;
use tgk_term::harness::{Outcome, Profile};

const TIMEOUT: Duration = Duration::from_secs(60);

/// Runs `tg` inside a scripted terminal and returns its exit outcome and normalized output.
fn tg(profile: Profile, args: &[&str]) -> (Outcome, String) {
    let session = common::harness(profile)
        .spawn(env!("CARGO_BIN_EXE_tg"), args)
        .expect("tg starts");
    let outcome = session.wait(TIMEOUT).expect("tg ends");
    let output = String::from_utf8_lossy(&outcome.output).replace("\r\n", "\n");
    (outcome, output)
}

/// Extracts the report printed after the alternate screen closes.
fn report(output: &str) -> &str {
    let left = output
        .rfind("\x1b[?1049l")
        .expect("the alternate screen was left");
    let start = output[left..]
        .find(['{', 't'])
        .map_or(output.len(), |offset| left + offset);
    &output[start..]
}

fn runs(report: &str) -> Vec<&str> {
    report.split("\"workload\": ").skip(1).collect()
}

fn number(text: &str, name: &str) -> f64 {
    let key = format!("\"{name}\": ");
    let start = text.find(&key).expect(name) + key.len();
    let end = text[start..]
        .find([',', '\n'])
        .map_or(text.len(), |offset| start + offset);
    text[start..end].parse().expect("a number")
}

#[test]
fn every_transport_is_measured_with_every_strategy_that_suits_it() {
    // Disable dynamic resolution so full-resolution scaling is deterministic, and run long enough
    // for the tiled warmup frame to finish before measurement begins.
    let (outcome, output) = tg(
        Profile::ghostty(),
        &[
            "--dynamic-resolution",
            "off",
            "bench",
            "--workload",
            "partial",
            "--duration",
            "0.5",
            "--json",
        ],
    );
    assert!(outcome.status.success(), "{output:?}");
    let report = report(&output);
    assert!(report.starts_with("{\n  \"tg\": "), "{report}");
    assert!(report.contains("\"name\": \"ghostty\""), "{report}");
    let runs = runs(report);
    let kinds: Vec<(&str, &str)> = runs
        .iter()
        .map(|run| {
            let field = |name: &str| {
                let key = format!("\"{name}\": \"");
                let start = run.find(&key).expect(name) + key.len();
                &run[start..start + run[start..].find('"').expect("a string")]
            };
            (field("transport"), field("strategy"))
        })
        .collect();
    assert_eq!(
        kinds,
        [
            ("shm", "single"),
            ("shm", "tiled"),
            ("file", "single"),
            ("file", "tiled"),
            ("inline", "single"),
        ]
    );
    for run in &runs {
        assert!(number(run, "frames") > 0.0, "{run}");
        assert!(number(run, "fps") > 0.0, "{run}");
    }
    // Single-frame runs upload 100% of pixels; tiled runs only upload damaged tiles (typically
    // ~25%, up to 75% under heavy load when frames coalesce).
    assert!((number(runs[0], "pixel_share") - 1.0).abs() < 1e-9);
    assert!((number(runs[1], "tiled_share") - 1.0).abs() < 1e-9);
    assert!(number(runs[1], "pixel_share") < 0.75, "{}", runs[1]);
}

#[test]
fn the_text_report_has_a_row_per_run() {
    // Over SSH only inline transport works and terminal CPU time is unavailable.
    let (outcome, output) = tg(
        Profile::ghostty().over_ssh(),
        &["bench", "--workload", "motion", "--duration", "0.2"],
    );
    assert!(outcome.status.success(), "{output:?}");
    let report = report(&output);
    assert!(
        report.starts_with("tg bench: ghostty 1.4.0, 1280x782 px, max 60 fps, 0.2 s/run\n"),
        "{report}"
    );
    let rows: Vec<&str> = report
        .lines()
        .filter(|line| line.starts_with("motion "))
        .collect();
    assert_eq!(rows.len(), 1, "{report}");
    assert!(
        rows[0].starts_with("motion   inline    single "),
        "{report}"
    );
    assert!(
        report.contains("CPU: unavailable (terminal is running remotely)."),
        "{report}"
    );
}

#[test]
fn a_terminal_without_graphics_is_a_missing_capability() {
    let (outcome, output) = tg(Profile::no_graphics(), &["bench"]);
    assert_eq!(outcome.status.code(), Some(3), "{output:?}");
    assert!(
        output.contains("Error: this terminal lacks Terminal Graphics Protocol support"),
        "{output:?}"
    );
}

#[test]
fn a_transport_the_terminal_rejects_is_a_missing_capability() {
    let (outcome, output) = tg(
        Profile::ghostty().over_ssh(),
        &["--transport", "shm", "bench", "--workload", "motion"],
    );
    assert_eq!(outcome.status.code(), Some(3), "{output:?}");
    assert!(
        output.contains("Error: terminal rejected shared memory transport: EBADF: invalid data"),
        "{output:?}"
    );
}

#[test]
fn pages_are_measured_as_they_move() {
    if !host_found() {
        return;
    }
    let (outcome, output) = tg(
        Profile::ghostty(),
        &[
            "--transport",
            "shm",
            "bench",
            "--renderer",
            "ladybird",
            "--workload",
            "motion",
            "--duration",
            "0.5",
            "--json",
        ],
    );
    assert!(outcome.status.success(), "{output:?}");
    let report = report(&output);
    assert!(report.contains("\"renderer\": \"ladybird\""), "{report}");
    // Both single and tiled strategies run on the panning map.
    let runs = runs(report);
    assert_eq!(runs.len(), 2, "{report}");
    for run in &runs {
        assert!(number(run, "frames") > 0.0, "{run}");
    }
}
