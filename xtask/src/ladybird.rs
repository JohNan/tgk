//! `cargo xtask ladybird` and `cargo xtask ladybird-tip`: builds Ladybird from clean cached
//! clones.
//!
//! `ladybird` builds the pinned revision in tgk's cache directory (surviving `cargo clean` and
//! staying isolated from local checkouts) for `cargo xtask runtime`. `ladybird-tip` builds
//! Ladybird `master` and `tgk-ladybird-host` against it in a separate clone to catch upstream
//! interface changes early.
//!
//! Builds use Ladybird's `Release` preset with baseline CPU targeting, ccache disabled,
//! `BUILD_BROWSER_TESTS_ONLY` to skip library tests but keep `test-web` (which `host` copies its
//! flags from) and `-ffile-prefix-map` / `--remap-path-prefix` to scrub local machine paths. They
//! also set `LADYBIRD_BUILD_QT` on Linux (since helpers build alongside the browser UI) and
//! `MACOSX_DEPLOYMENT_TARGET` on macOS so third-party dependencies link against the same minimum OS
//! version as Ladybird.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

use tgk_core::UserDirectory;
use tgk_ladybird::runtime::short_revision;

use crate::Error;
use crate::files::{self, text};
use crate::host::{self, CMakeCache, Ladybird};
use crate::step::Step;

const REPOSITORY: &str = "https://github.com/LadybirdBrowser/ladybird.git";
const BRANCH: &str = "master";
const TIP_HOST: &str = "target/ladybird-host-tip";
const PRESET: &str = "Release";

type CacheOption = (&'static str, &'static str, String);

/// CMake cache options for reproducible runtime builds. Explicitly overrides `CMAKE_C_FLAGS` /
/// `CMAKE_CXX_FLAGS` so local environment flags never leak into distributed binaries.
fn options(directory: &Path) -> Vec<CacheOption> {
    let prefix_map = format!("-ffile-prefix-map={}=ladybird", directory.display());
    let mut options = vec![
        ("BUILD_BROWSER_TESTS_ONLY", "BOOL", "ON".to_owned()),
        ("LADYBIRD_BASELINE_CPU_TARGET", "BOOL", "ON".to_owned()),
        ("LADYBIRD_ENABLE_CCACHE", "BOOL", "OFF".to_owned()),
        ("CMAKE_C_FLAGS", "STRING", prefix_map.clone()),
        ("CMAKE_CXX_FLAGS", "STRING", prefix_map),
    ];
    if cfg!(target_os = "linux") {
        options.push(("LADYBIRD_BUILD_QT", "BOOL", "ON".to_owned()));
    }
    options
}

#[derive(Debug, Clone)]
pub(crate) struct Options {
    pub(crate) clean: bool,
}

pub(crate) fn clone_directory() -> Result<PathBuf, Error> {
    cache_directory("ladybird")
}

fn cache_directory(name: &str) -> Result<PathBuf, Error> {
    UserDirectory::Cache
        .path()
        .map(|cache| cache.join(name))
        .ok_or_else(|| {
            Error::Ladybird(
                "cannot determine tgk's cache directory: HOME is not an absolute path".to_owned(),
            )
        })
}

pub(crate) fn tip() -> Result<(), Error> {
    let started = Instant::now();
    let directory = cache_directory("ladybird-tip")?;
    let path = init_clone(&directory)?;
    for step in fetch_steps(path, BRANCH) {
        step.run(&directory)?;
    }
    let revision = head(&directory)?;
    clean_tree(&directory, "ladybird-tip")?;
    build_clone(&directory, &directory.join(host::BUILD_DIR))?;
    let ladybird = Ladybird::locate(Some(&directory))?;
    let output = files::root()?.join(TIP_HOST);
    let executable = host::build(&ladybird, &revision, &host::Placement::Developer { output })?;
    host::check_protocol(&executable)?;
    let pinned = host::pinned_revision()?;
    eprintln!(
        "\n==> host built against Ladybird {BRANCH} {} (pinned: {}) in {:.1} min: {}",
        short_revision(&revision),
        short_revision(&pinned),
        started.elapsed().as_secs_f64() / 60.0,
        executable.display()
    );
    Ok(())
}

/// Returns the cached build of the pinned Ladybird revision, verifying it is clean and complete.
pub(crate) fn built() -> Result<Ladybird, Error> {
    let directory = clone_directory()?;
    let pinned = host::pinned_revision()?;
    let missing = || {
        Error::Ladybird(format!(
            "no build of Ladybird {} found in {}; run `cargo xtask ladybird` first",
            short_revision(&pinned),
            directory.display()
        ))
    };
    let ladybird = Ladybird::locate(Some(&directory)).map_err(|_| missing())?;
    if head(&directory)? != pinned {
        return Err(missing());
    }
    clean_tree(&directory, "ladybird")?;
    Ok(ladybird)
}

pub(crate) fn run(options: &Options) -> Result<(), Error> {
    let started = Instant::now();
    let directory = clone_directory()?;
    let pinned = host::pinned_revision()?;
    let path = init_clone(&directory)?;
    if head(&directory).ok().as_deref() != Some(pinned.as_str()) {
        for step in fetch_steps(path, &pinned) {
            step.run(&directory)?;
        }
    }
    let found = head(&directory)?;
    if found != pinned {
        return Err(Error::Ladybird(format!(
            "clone in {} is at {found}, expected pinned revision {pinned}",
            directory.display()
        )));
    }
    clean_tree(&directory, "ladybird")?;

    let build = directory.join(host::BUILD_DIR);
    if options.clean && build.exists() {
        eprintln!("==> removing previous build at {}", build.display());
        files::remove(&build)?;
    }
    build_clone(&directory, &build)?;
    eprintln!(
        "\n==> built Ladybird {} in {} ({:.1} min)",
        short_revision(&pinned),
        build.display(),
        started.elapsed().as_secs_f64() / 60.0
    );
    Ok(())
}

fn build_clone(directory: &Path, build: &Path) -> Result<(), Error> {
    seed(directory, build)?;
    configure_cargo(directory)?;
    for step in build_steps(directory, build)? {
        step.run(directory)?;
    }
    Ok(())
}

fn init_clone(directory: &Path) -> Result<&str, Error> {
    files::create_dir(directory)?;
    let path = text(directory)?;
    if !directory.join(".git").exists() {
        Step::program(
            "initializing git repository for clone",
            "git",
            ["-C", path, "init", "-q"],
        )
        .run(directory)?;
    }
    Ok(path)
}

fn fetch_steps(path: &str, revision: &str) -> [Step; 2] {
    [
        Step::program(
            format!("fetching Ladybird {}", short_revision(revision)),
            "git",
            [
                "-C",
                path,
                "fetch",
                "--depth",
                "1",
                "--no-tags",
                REPOSITORY,
                revision,
            ],
        ),
        Step::program(
            "checking out revision",
            "git",
            [
                "-C",
                path,
                "-c",
                "advice.detachedHead=false",
                "checkout",
                "-q",
                "--detach",
                "FETCH_HEAD",
            ],
        ),
    ]
}

/// Pre-seeds `CMakeCache.txt` before Ladybird's first configure so `Meta/ladybird.py` sees options
/// like `LADYBIRD_BUILD_QT` when deciding which vcpkg dependencies to build.
fn seed(directory: &Path, build: &Path) -> Result<(), Error> {
    let cache = build.join("CMakeCache.txt");
    if cache.exists() {
        return Ok(());
    }
    files::create_dir(build)?;
    files::write(&cache, seeded_cache(&options(directory)))
}

/// Isolated `CARGO_HOME` alongside the clone (`ladybird-cargo`) to keep Ladybird's downloaded
/// crates separate from the user's `~/.cargo`.
fn cargo_home(directory: &Path) -> PathBuf {
    let mut name = directory.file_name().unwrap_or_default().to_owned();
    name.push("-cargo");
    directory.with_file_name(name)
}

/// Writes `config.toml` in Ladybird's `CARGO_HOME` to remap local paths in its Rust crates.
/// Cargo merges `target.'cfg(all())'.rustflags` with Ladybird's target-specific flags.
fn configure_cargo(directory: &Path) -> Result<(), Error> {
    let home = cargo_home(directory);
    files::create_dir(&home)?;
    files::write(&home.join("config.toml"), cargo_config(directory, &home))
}

fn cargo_config(directory: &Path, home: &Path) -> String {
    let string = |path: &Path| {
        path.display()
            .to_string()
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
    };
    format!(
        "# Generated by `cargo xtask ladybird`.\n\
         [target.'cfg(all())']\n\
         rustflags = [\n    \
         \"--remap-path-prefix={}=cargo\",\n    \
         \"--remap-path-prefix={}=ladybird\",\n\
         ]\n",
        string(home),
        string(directory)
    )
}

fn build_steps(directory: &Path, build: &Path) -> Result<Vec<Step>, Error> {
    let script = text(&directory.join("Meta/ladybird.py"))?.to_owned();
    let options = options(directory);
    let mut environment = vec![("CARGO_HOME", text(&cargo_home(directory))?.to_owned())];
    if cfg!(target_os = "macos") {
        environment.push(("MACOSX_DEPLOYMENT_TARGET", deployment_target(directory)?));
    }
    let in_environment = |step: Step| {
        environment
            .iter()
            .fold(step, |step, (name, value)| step.env(name, value.clone()))
    };
    let mut steps = Vec::new();
    if !build.join("build.ninja").is_file() {
        // Trigger initial configure + vcpkg setup using CMake's cheap `rebuild_cache` target.
        steps.push(in_environment(Step::program(
            "configuring Ladybird and building dependencies",
            "python3",
            [
                script.as_str(),
                "build",
                "--preset",
                PRESET,
                "rebuild_cache",
            ],
        )));
    }
    let set = CMakeCache::read(build).is_ok_and(|cache| {
        options
            .iter()
            .all(|(name, _, value)| cache.get(name) == Some(value.as_str()))
    });
    if !set {
        let mut args: Vec<String> = options
            .iter()
            .map(|(name, kind, value)| format!("-D{name}:{kind}={value}"))
            .collect();
        args.push(text(build)?.to_owned());
        steps.push(Step::program(
            "applying runtime CMake options",
            "cmake",
            args,
        ));
    }
    steps.push(in_environment(Step::program(
        "building Ladybird",
        "python3",
        [script.as_str(), "build", "--preset", PRESET],
    )));
    Ok(steps)
}

fn deployment_target(directory: &Path) -> Result<String, Error> {
    deployment_target_in(&files::read(&directory.join("CMakeLists.txt"))?).ok_or_else(|| {
        Error::Ladybird(format!(
            "{} does not set CMAKE_OSX_DEPLOYMENT_TARGET",
            directory.join("CMakeLists.txt").display()
        ))
    })
}

fn deployment_target_in(lists: &str) -> Option<String> {
    lists.lines().find_map(|line| {
        let value = line
            .trim()
            .strip_prefix("set(CMAKE_OSX_DEPLOYMENT_TARGET")?
            .split([' ', ')'])
            .find(|word| !word.is_empty())?
            .trim_matches('"');
        (!value.is_empty()).then(|| value.to_owned())
    })
}

fn seeded_cache(options: &[CacheOption]) -> String {
    options
        .iter()
        .fold(String::new(), |mut cache, (name, kind, value)| {
            let _ = writeln!(cache, "{name}:{kind}={value}");
            cache
        })
}

fn head(directory: &Path) -> Result<String, Error> {
    git(directory, &["rev-parse", "--verify", "--quiet", "HEAD"]).map(|text| text.trim().to_owned())
}

fn clean_tree(directory: &Path, task: &str) -> Result<(), Error> {
    let changes = git(directory, &["status", "--porcelain"])?;
    if changes.trim().is_empty() {
        Ok(())
    } else {
        Err(Error::Ladybird(format!(
            "clone in {} has local modifications; delete it and rerun `cargo xtask {task}`\n\
             {changes}",
            directory.display()
        )))
    }
}

fn git(directory: &Path, args: &[&str]) -> Result<String, Error> {
    let path = text(directory)?;
    Step::program(
        format!("checking git state in {}", directory.display()),
        "git",
        ["-C", path].iter().chain(args),
    )
    .output(directory)
}
