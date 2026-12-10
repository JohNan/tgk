//! `cargo xtask nightly`: runs the slower fuzzing and Kitty oracle suites.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant};

use crate::step::{self, Step};
use crate::{Error, workspace_root};

/// Pinned nightly toolchain for `libFuzzer` instrumentation, kept fixed so runs stay comparable.
pub(crate) const NIGHTLY: &str = "nightly-2026-12-03";

pub(crate) const FUZZ_TARGETS: [&str; 5] = ["input", "replies", "model", "host_protocol", "json"];

/// Targets that parse terminal byte streams and benefit from the escape-sequence dictionary.
const TERMINAL_TARGETS: [&str; 3] = ["input", "replies", "model"];

pub(crate) const DEFAULT_SECONDS: u32 = 600;

/// Fallback path for kitty on macOS when it isn't on `PATH`.
const KITTY_APP: &str = "/Applications/kitty.app/Contents/MacOS/kitty";

#[derive(Debug, Clone)]
pub(crate) struct Options {
    pub(crate) fuzz: bool,
    pub(crate) oracle: bool,
    pub(crate) seconds: u32,
}

pub(crate) fn run(options: &Options) -> Result<(), Error> {
    let all = !options.fuzz && !options.oracle;
    // Check prerequisites up front so a missing tool fails immediately instead of after fuzzing.
    if all || options.fuzz {
        require_fuzzing()?;
    }
    let kitty = if all || options.oracle {
        Some(find_kitty()?)
    } else {
        None
    };
    let root = workspace_root();
    let mut timings = Vec::new();
    if all || options.fuzz {
        let build = build_step();
        timings.push((build.title().to_owned(), build.run(root)?));
        timings.push((
            format!("fuzzing for {} s", options.seconds),
            fuzz(options.seconds, root)?,
        ));
    }
    if let Some(kitty) = kitty {
        let oracle = oracle_step(&kitty);
        timings.push((oracle.title().to_owned(), oracle.run(root)?));
    }
    step::report("nightly", &timings);
    Ok(())
}

fn oracle_step(kitty: &Path) -> Step {
    Step::cargo(
        "kitty oracle tests",
        ["test", "--locked", "--package", "tgk", "--test", "oracle"],
    )
    .env("TGK_KITTY", kitty.display().to_string())
}

fn find_kitty() -> Result<PathBuf, Error> {
    let on_path = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|directory| directory.join("kitty"))
            .find(|candidate| candidate.is_file())
    });
    on_path
        .or_else(|| Some(PathBuf::from(KITTY_APP)).filter(|app| app.is_file()))
        .ok_or_else(|| Error::MissingTool {
            tool: "kitty".to_owned(),
            install: "brew install --cask kitty".to_owned(),
        })
}

/// Shared `cargo-fuzz` flags. Sanitizers are disabled because the fuzzed crates are safe Rust
/// (overflow checks and debug assertions remain enabled).
const FUZZ_BUILD: [&str; 6] = [
    "--fuzz-dir",
    "fuzz",
    "--target-dir",
    "target/fuzz",
    "--sanitizer",
    "none",
];

fn build_step() -> Step {
    let args = [&["run", NIGHTLY, "cargo", "fuzz", "build"][..], &FUZZ_BUILD].concat();
    Step::program("building fuzz targets", "rustup", args)
}

fn fuzz_step(target: &str, seconds: u32) -> Step {
    let corpus = format!("fuzz/corpus/{target}");
    let seeds = format!("fuzz/seeds/{target}");
    let time = format!("-max_total_time={seconds}");
    let dictionary: &[&str] = if TERMINAL_TARGETS.contains(&target) {
        &["-dict=fuzz/terminal.dict"]
    } else {
        &[]
    };
    let args = [
        &["run", NIGHTLY, "cargo", "fuzz", "run"][..],
        &FUZZ_BUILD,
        &[target, &corpus, &seeds, "--", &time, "-timeout=10"],
        dictionary,
    ]
    .concat();
    Step::program(format!("fuzzing {target}"), "rustup", args)
}

/// Runs all fuzz targets in parallel for `seconds`, logging each to `target/fuzz/<target>.log`.
fn fuzz(seconds: u32, root: &Path) -> Result<Duration, Error> {
    eprintln!(
        "\n==> fuzzing {} in parallel for {seconds} s each",
        FUZZ_TARGETS.join(", ")
    );
    let started = Instant::now();
    let mut running: Vec<(Step, PathBuf, Child)> = Vec::new();
    for target in FUZZ_TARGETS {
        let corpus = root.join("fuzz/corpus").join(target);
        fs::create_dir_all(&corpus).map_err(|source| Error::Io {
            action: format!("create {}", corpus.display()),
            source,
        })?;
        let step = fuzz_step(target, seconds);
        let relative = format!("target/fuzz/{target}.log");
        eprintln!("$ {step} > {relative}");
        let log = root.join(relative);
        let output = File::create(&log).map_err(|source| Error::Io {
            action: format!("create {}", log.display()),
            source,
        })?;
        let errors = output.try_clone().map_err(|source| Error::Io {
            action: format!("duplicate handle for {}", log.display()),
            source,
        })?;
        let child = step
            .command(root)
            .stdout(output)
            .stderr(errors)
            .spawn()
            .map_err(|source| step.spawn_error(source))?;
        running.push((step, log, child));
    }
    let mut failure = None;
    for (step, log, mut child) in running {
        let status = child.wait().map_err(|source| step.spawn_error(source))?;
        let text = fs::read_to_string(&log).unwrap_or_default();
        // Clean libFuzzer runs finish with a "Done N runs in S second(s)" summary line.
        let summary = text.lines().rev().find(|line| line.starts_with("Done "));
        eprintln!("{}: {}", step.title(), summary.unwrap_or("no summary"));
        if !status.success() && failure.is_none() {
            let lines: Vec<&str> = text.lines().collect();
            eprintln!("{}", lines[lines.len().saturating_sub(40)..].join("\n"));
            failure = Some(step.failure(status));
        }
    }
    failure.map_or_else(|| Ok(started.elapsed()), Err)
}

fn require_fuzzing() -> Result<(), Error> {
    if step::succeeds("rustup", &["run", NIGHTLY, "cargo", "fuzz", "--version"]) {
        Ok(())
    } else {
        Err(Error::MissingTool {
            tool: format!("{NIGHTLY} toolchain or cargo-fuzz"),
            install: format!(
                "rustup toolchain install {NIGHTLY} --profile minimal && \
                 cargo install --locked cargo-fuzz"
            ),
        })
    }
}
