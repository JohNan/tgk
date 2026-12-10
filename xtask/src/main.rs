//! Development automation for tgk, invoked via `cargo xtask <task>` (aliased in
//! `.cargo/config.toml`).
//!
//! - `ci`: run all commit-gating checks.
//! - `fetch-echarts-examples`: vendor the official ECharts examples and their data, and regenerate
//!   the embedded corpus table in `tg`.
//! - `golden`: run the ECharts visual regression suite against the reference images (`--update`
//!   refreshes changed images and writes a side-by-side HTML report).
//! - `gen-diacritics`: regenerate the Unicode placeholder diacritics table from Kitty's published
//!   list.
//! - `gen-licenses`: gather third-party Rust crate licenses for `tg --licenses`.
//! - `gen-host-protocol`: regenerate the Ladybird C++ protocol headers, golden vectors, and fuzz
//!   seeds.
//! - `host`: build `tgk-ladybird-host` against a Ladybird build.
//! - `ladybird`: build the pinned Ladybird revision from a clean clone in tgk's cache directory.
//! - `runtime`: assemble, sign, archive, and verify the bundled Ladybird runtime.
//! - `package`: build and verify user-facing `tg` packages with the bundled runtime.
//! - `linux`: run an xtask inside the Linux build container (e.g., `cargo xtask linux runtime`).
//! - `nightly`: run the slower fuzzing and Kitty oracle suites.
//! - `ladybird-tip`: build Ladybird `master` and `tgk-ladybird-host` against it to catch upstream
//!   breakage early.
//!
//! Each external command is echoed before running so any failing step can be reproduced by hand.

#![forbid(unsafe_code)]

mod ci;
mod container;
mod diacritics;
mod examples;
mod fetch;
mod files;
mod golden;
mod host;
mod ladybird;
mod licenses;
mod nightly;
mod package;
mod protocol;
mod runtime;
mod step;
#[cfg(test)]
mod tidy;

use std::path::{Path, PathBuf};
use std::process::{ExitCode, ExitStatus};
use std::{fmt, io};

use bpaf::{Args, OptionParser, Parser, any, construct, long, positional, pure};

fn main() -> ExitCode {
    let task = match options().run_inner(Args::current_args().set_name("cargo xtask")) {
        Ok(task) => task,
        Err(failure) => {
            // `--help` is reported as a failure too, with exit code 0.
            failure.print_message(100);
            return if failure.exit_code() == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
    };
    match task.run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Debug, Clone)]
enum Task {
    Ci,
    FetchEchartsExamples {
        check: bool,
    },
    Golden {
        update: bool,
    },
    GenDiacritics {
        source: Option<PathBuf>,
        check: bool,
    },
    GenHostProtocol {
        check: bool,
    },
    GenLicenses {
        check: bool,
    },
    Host(host::Options),
    Ladybird(ladybird::Options),
    Runtime(runtime::Options),
    Package(package::Options),
    Linux(container::Options),
    Nightly(nightly::Options),
    LadybirdTip,
}

impl Task {
    fn run(self) -> Result<(), Error> {
        match self {
            Self::Ci => ci::run(),
            Self::FetchEchartsExamples { check } => examples::run(check),
            Self::Golden { update } => golden::run(update),
            Self::GenDiacritics { source, check } => diacritics::run(source.as_deref(), check),
            Self::GenHostProtocol { check } => protocol::run(check),
            Self::GenLicenses { check } => licenses::run(check),
            Self::Host(options) => host::run(&options),
            Self::Ladybird(options) => ladybird::run(&options),
            Self::Runtime(options) => runtime::run(&options),
            Self::Package(options) => package::run(&options),
            Self::Linux(options) => container::run(&options),
            Self::Nightly(options) => nightly::run(&options),
            Self::LadybirdTip => ladybird::tip(),
        }
    }
}

fn options() -> OptionParser<Task> {
    let ci = pure(Task::Ci)
        .to_options()
        .descr("Run all commit-gating checks")
        .footer(
            "Runs formatting, clippy, tests, docs, and cargo-deny, then cross-checks clippy for \
             the Linux targets.",
        )
        .command("ci");
    let fetch_echarts_examples = fetch_echarts_examples();
    let golden = golden();
    let source = long("source")
        .help("Read the diacritics list from FILE instead of downloading it")
        .argument::<PathBuf>("FILE")
        .optional();
    let check = long("check")
        .help("Verify the checked-in table is up to date without writing")
        .switch();
    let gen_diacritics = construct!(Task::GenDiacritics { source, check })
        .to_options()
        .descr("Generate the Unicode placeholder diacritics table for tgk-protocol")
        .footer("Downloads the list with curl from Kitty's repository at the pinned commit.")
        .command("gen-diacritics");
    let check = long("check")
        .help("Verify the checked-in files are up to date without writing")
        .switch();
    let gen_host_protocol = construct!(Task::GenHostProtocol { check })
        .to_options()
        .descr("Generate the Ladybird host protocol headers, golden vectors, and fuzz seeds")
        .footer("Generated from the protocol schema defined in tgk-ladybird.")
        .command("gen-host-protocol");
    let check = long("check")
        .help("Verify the checked-in license file is up to date without writing")
        .switch();
    let gen_licenses = construct!(Task::GenLicenses { check })
        .to_options()
        .descr("Gather third-party crate licenses printed by `tg --licenses`")
        .footer("Collected from the crates' license files according to Cargo.lock.")
        .command("gen-licenses");
    let host = host();
    let ladybird = ladybird();
    let runtime = runtime();
    let package = package();
    let linux = linux();
    let nightly = nightly();
    let ladybird_tip = pure(Task::LadybirdTip)
        .to_options()
        .descr("Build the Ladybird host against Ladybird's latest master commit")
        .footer(
            "Fetches Ladybird master into a separate clone in tgk's cache directory and builds it \
             with the same release settings as `cargo xtask ladybird` (a full build on the first \
             run). Outputs the host binary to target/ladybird-host-tip.",
        )
        .command("ladybird-tip");
    construct!([
        ci,
        fetch_echarts_examples,
        golden,
        gen_diacritics,
        gen_host_protocol,
        gen_licenses,
        host,
        ladybird,
        runtime,
        package,
        linux,
        nightly,
        ladybird_tip
    ])
    .to_options()
    .descr("Development automation for tgk")
}

fn host() -> impl Parser<Task> {
    let ladybird = long("ladybird")
        .help("Path to a Ladybird checkout with a Build/release build")
        .argument::<PathBuf>("DIR")
        .optional();
    let any_revision = long("any-revision")
        .help("Allow building against a revision other than the pinned one")
        .switch();
    construct!(host::Options {
        ladybird,
        any_revision
    })
    .map(Task::Host)
    .to_options()
    .descr("Build tgk-ladybird-host against a Ladybird build")
    .footer(
        "Uses --ladybird, then LADYBIRD_SOURCE_DIR, then tgk's cached clone from \
         `cargo xtask ladybird` (read-only). Outputs the host binary to target/ladybird-host.",
    )
    .command("host")
}

fn ladybird() -> impl Parser<Task> {
    let clean = long("clean")
        .help("Delete the previous build directory and rebuild from scratch")
        .switch();
    construct!(ladybird::Options { clean })
        .map(Task::Ladybird)
        .to_options()
        .descr("Build the pinned Ladybird revision from a clean clone")
        .footer(
            "Fetches the pinned revision from GitHub into tgk's cache directory \
             (~/Library/Caches/tgk/ladybird on macOS) and builds it using Ladybird's Release \
             preset with baseline CPU targeting and ccache disabled. `cargo xtask runtime` \
             packages this build. Pass VCPKG_BINARY_SOURCES to reuse a vcpkg binary cache.",
        )
        .command("ladybird")
}

fn signing(notary_help: &'static str) -> impl Parser<runtime::Signing> {
    let identity = long("identity")
        .help("Sign with this Developer ID identity instead of ad-hoc signing")
        .argument::<String>("IDENTITY")
        .optional();
    let notary_profile = long("notary-profile")
        .help(notary_help)
        .argument::<String>("PROFILE")
        .optional();
    construct!(identity, notary_profile)
        .guard(
            |(identity, profile)| identity.is_some() || profile.is_none(),
            "--notary-profile requires --identity (notarization needs a Developer ID)",
        )
        .guard(
            |(identity, _)| identity.is_none() || cfg!(target_os = "macos"),
            "--identity is only supported on macOS (Linux builds are unsigned)",
        )
        .map(|(identity, notary_profile)| match identity {
            Some(identity) => runtime::Signing::DeveloperId {
                identity,
                notary_profile,
            },
            None => runtime::Signing::AdHoc,
        })
}

fn runtime() -> impl Parser<Task> {
    let signing = signing("Notarize the runtime with Apple using this notarytool keychain profile");
    construct!(runtime::Options { signing })
        .map(Task::Runtime)
        .to_options()
        .descr("Assemble, archive, and verify the bundled Ladybird runtime")
        .footer(
            "Takes the build from `cargo xtask ladybird`, strips out the browser UI, compiles \
             tgk-ladybird-host against it, signs all binaries on macOS (ad hoc or with a \
             Developer ID), and writes the runtime archive, license bundle, manifest, and LGPL \
             source archive into target/runtime. Then unpacks and verifies every file, and runs \
             the ECharts golden suite while checking that no process maps binaries outside the \
             runtime and system directories.",
        )
        .command("runtime")
}

fn package() -> impl Parser<Task> {
    let signing = signing("Notarize the package with Apple using this notarytool keychain profile");
    construct!(package::Options { signing })
        .map(Task::Package)
        .to_options()
        .descr("Build and verify release packages containing tg and the Ladybird runtime")
        .footer(
            "Bundles a release build of tg, the runtime from `cargo xtask runtime` under libexec, \
             shell completions, LICENSE, and a README into target/package. Produces a zip and \
             Homebrew cask on macOS (notarizing tg when given a Developer ID and notary profile), \
             or a .tar.gz and .deb package on Linux, along with SHA-256 digests and the LGPL source \
             archive. Verifies the unpacked package end-to-end before finishing.",
        )
        .command("package")
}

fn linux() -> impl Parser<Task> {
    let architecture = long("arch")
        .help("Container architecture: x86_64 or arm64")
        .argument::<container::Architecture>("ARCH")
        .fallback(container::Architecture::X86_64);
    let name = positional::<String>("TASK").help("Task to run inside the container");
    // Let `--help` / `-h` show help for `linux` itself rather than forwarding to the inner task.
    let args = any::<String, _, _>("ARG", |arg| (arg != "--help" && arg != "-h").then_some(arg))
        .help("Options and arguments for the inner task")
        .many();
    construct!(architecture, name, args)
        .map(|(architecture, name, args)| {
            Task::Linux(container::Options {
                architecture,
                task: [name].into_iter().chain(args).collect(),
            })
        })
        .to_options()
        .descr("Run an xtask inside the Linux build container")
        .footer(
            "Builds and runs the Ubuntu 24.04 container from packaging/linux/Dockerfile with the \
             pinned Rust toolchain and Ladybird's build dependencies. Mounts this workspace and \
             writes build artifacts to target/linux-x86_64 or target/linux-arm64. Requires a \
             Docker engine supporting the target architecture: on Apple Silicon, arm64 runs \
             natively and x86_64 can build under Rosetta (`colima start --vz-rosetta`), though \
             runtime verification must run on a native x86_64 host because Ladybird's sandbox \
             does not start under Rosetta.",
        )
        .command("linux")
}

fn nightly() -> impl Parser<Task> {
    let fuzz = long("fuzz").help("Run the fuzz targets").switch();
    let oracle = long("oracle")
        .help("Run the Kitty oracle tests against the reference terminal model")
        .switch();
    let seconds = long("seconds")
        .help("Duration to fuzz each target")
        .argument::<u32>("SECONDS")
        .guard(|seconds| *seconds > 0, "fuzzing requires at least 1 second")
        .fallback(nightly::DEFAULT_SECONDS)
        .display_fallback();
    construct!(nightly::Options {
        fuzz,
        oracle,
        seconds
    })
    .map(Task::Nightly)
    .to_options()
    .descr("Run the slow fuzzing and oracle suites")
    .footer(
        "Runs both suites if neither --fuzz nor --oracle is passed. Fuzzing requires the pinned \
         nightly toolchain and cargo-fuzz; the oracle suite requires kitty on PATH or installed \
         in /Applications on macOS.",
    )
    .command("nightly")
}

fn fetch_echarts_examples() -> impl Parser<Task> {
    let check = long("check")
        .help("Verify the vendored files are up to date without writing")
        .switch();
    construct!(Task::FetchEchartsExamples { check })
        .to_options()
        .descr("Vendor the official ECharts examples used by the golden test suite")
        .footer(
            "Downloads the example scripts and JSON data from apache/echarts-website at a pinned \
             commit using curl into assets/echarts/examples, and regenerates \
             crates/tg/src/examples/corpus.rs.",
        )
        .command("fetch-echarts-examples")
}

fn golden() -> impl Parser<Task> {
    let update = long("update")
        .help("Update changed reference images and generate a review report")
        .switch();
    construct!(Task::Golden { update })
        .to_options()
        .descr("Check the official ECharts examples against their golden reference images")
        .footer(
            "Builds tgk-ladybird-host and runs tg's ECharts validation suite. Writes a \
             side-by-side HTML diff report to target/golden/echarts/report.html for any new or \
             changed images compared with tests/golden/echarts.",
        )
        .command("golden")
}

fn workspace_root() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/.."))
}

/// Writes generated `contents` to `file` (creating parent directories as needed), or with `check`
/// verifies that the file on disk already matches.
fn write_generated(
    file: &str,
    contents: &[u8],
    check: bool,
    task: &'static str,
) -> Result<(), Error> {
    let path = workspace_root().join(file);
    if check {
        if std::fs::read(&path).ok().as_deref() != Some(contents) {
            return Err(Error::Stale {
                path: PathBuf::from(file),
                task,
            });
        }
        eprintln!("{file} is up to date");
        return Ok(());
    }
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory).map_err(|source| Error::Io {
            action: format!("create {}", directory.display()),
            source,
        })?;
    }
    std::fs::write(&path, contents).map_err(|source| Error::Io {
        action: format!("write {}", path.display()),
        source,
    })?;
    eprintln!("wrote {file}");
    Ok(())
}

#[derive(Debug)]
enum Error {
    MissingTool {
        tool: String,
        install: String,
    },
    NotRunning {
        service: &'static str,
        start: &'static str,
    },
    Spawn {
        command: String,
        source: io::Error,
    },
    Failed {
        step: String,
        command: String,
        status: ExitStatus,
    },
    Io {
        action: String,
        source: io::Error,
    },
    Diacritics(String),
    Examples(String),
    Licenses(String),
    Ladybird(String),
    Runtime(String),
    Stale {
        path: PathBuf,
        task: &'static str,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingTool { tool, install } => {
                write!(f, "{tool} is not installed; install it with `{install}`")
            }
            Self::NotRunning { service, start } => {
                write!(f, "{service} is not running; start it with `{start}`")
            }
            Self::Spawn { command, source } => write!(f, "could not run `{command}`: {source}"),
            Self::Failed {
                step,
                command,
                status,
            } => match status.code() {
                Some(code) => write!(f, "{step} failed: `{command}` exited with status {code}"),
                None => write!(f, "{step} failed: `{command}` was terminated ({status})"),
            },
            Self::Io { action, source } => write!(f, "could not {action}: {source}"),
            Self::Diacritics(problem) => write!(f, "invalid diacritics list: {problem}"),
            Self::Licenses(problem) => write!(f, "failed to gather crate licenses: {problem}"),
            Self::Examples(problem) | Self::Ladybird(problem) | Self::Runtime(problem) => {
                f.write_str(problem)
            }
            Self::Stale { path, task } => write!(
                f,
                "{} is out of date; regenerate it with `cargo xtask {task}`",
                path.display()
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn { source, .. } | Self::Io { source, .. } => Some(source),
            Self::MissingTool { .. }
            | Self::NotRunning { .. }
            | Self::Failed { .. }
            | Self::Diacritics(_)
            | Self::Licenses(_)
            | Self::Examples(_)
            | Self::Ladybird(_)
            | Self::Runtime(_)
            | Self::Stale { .. } => None,
        }
    }
}
