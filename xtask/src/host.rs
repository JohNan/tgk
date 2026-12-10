//! `cargo xtask host`: builds `tgk-ladybird-host` against a Ladybird build.
//!
//! Compile and link flags are lifted directly from Ladybird's own `test-web` embedder in
//! `build.ninja` so that ABI and class layouts match Ladybird's libraries exactly. The Ladybird
//! checkout is only read; build outputs go to `target/ladybird-host`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Instant;

use crate::files::{self, read};
use crate::step::Step;
use crate::{Error, protocol, workspace_root};

const REVISION_FILE: &str = "hosts/ladybird/LADYBIRD_REVISION";
const SOURCES: &str = "hosts/ladybird/src";
const OUTPUT: &str = "target/ladybird-host";
const EXECUTABLE: &str = "tgk-ladybird-host";
pub(crate) const BUILD_DIR: &str = "Build/release";

/// `test-web` build targets in `build.ninja` from which we inherit compile and link flags.
const COMPILE_TARGET: &str = "Tests/LibWeb/test-web/CMakeFiles/test-web.dir/Application.cpp.o";
const LINK_TARGET: &str = "bin/test-web";

/// `test-web` flags excluded from the host build (keep warnings non-fatal, drop test-only defines,
/// and replace `LADYBIRD_BINARY_PATH` with `TGK_LADYBIRD_HELPERS`).
const DROPPED_FLAGS: [&str; 4] = [
    "-Werror",
    "-DHAS_PDFJS",
    "-DLADYBIRD_PYTHON_EXECUTABLE",
    "-DLADYBIRD_BINARY_PATH",
];

#[derive(Debug, Clone)]
pub(crate) struct Options {
    pub(crate) ladybird: Option<PathBuf>,
    pub(crate) any_revision: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ladybird {
    pub(crate) source: PathBuf,
    pub(crate) build: PathBuf,
}

impl Ladybird {
    /// Resolves the Ladybird checkout from `--ladybird`, `LADYBIRD_SOURCE_DIR`, or tgk's cached
    /// clone from `cargo xtask ladybird`.
    pub(crate) fn locate(explicit: Option<&Path>) -> Result<Self, Error> {
        let (source, remedy) = match (explicit, std::env::var_os("LADYBIRD_SOURCE_DIR")) {
            (Some(path), _) => (
                path.to_owned(),
                "from --ladybird; build it with `Meta/ladybird.py build`",
            ),
            (None, Some(path)) if !path.is_empty() => (
                PathBuf::from(path),
                "from LADYBIRD_SOURCE_DIR; build it with `Meta/ladybird.py build`",
            ),
            (None, _) => (
                crate::ladybird::clone_directory()?,
                "tgk's cached clone; run `cargo xtask ladybird`, or point to another checkout \
                 with --ladybird or LADYBIRD_SOURCE_DIR",
            ),
        };
        let source = source.canonicalize().unwrap_or(source);
        let build = source.join(BUILD_DIR);
        if !build.join("build.ninja").is_file() {
            return Err(Error::Ladybird(format!(
                "no Ladybird build found at {} ({remedy})",
                build.display()
            )));
        }
        Ok(Self { source, build })
    }

    fn revision(&self) -> Result<String, Error> {
        read(&self.build.join("COMMIT")).map(|text| text.trim().to_owned())
    }
}

#[derive(Debug)]
pub(crate) struct CMakeCache {
    path: PathBuf,
    text: String,
}

impl CMakeCache {
    pub(crate) fn read(build: &Path) -> Result<Self, Error> {
        let path = build.join("CMakeCache.txt");
        let text = read(&path)?;
        Ok(Self { path, text })
    }

    pub(crate) fn get(&self, name: &str) -> Option<&str> {
        self.text.lines().find_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key.split(':').next() == Some(name)).then_some(value)
        })
    }

    pub(crate) fn value(&self, name: &str) -> Result<&str, Error> {
        self.get(name)
            .ok_or_else(|| Error::Ladybird(format!("{} is missing {name}", self.path.display())))
    }
}

pub(crate) fn developer_output() -> Result<PathBuf, Error> {
    Ok(files::root()?.join(OUTPUT))
}

pub(crate) fn developer_host() -> Result<PathBuf, Error> {
    Ok(developer_output()?.join(EXECUTABLE))
}

pub(crate) fn naming(step: Step, host: &Path) -> Result<Step, Error> {
    Ok(step.env("TGK_LADYBIRD_HOST", files::text(host)?))
}

pub(crate) fn build_step() -> Step {
    Step::cargo(
        "Ladybird host",
        ["run", "--locked", "--package", "xtask", "--", "host"],
    )
}

pub(crate) fn pinned_revision() -> Result<String, Error> {
    Ok(read(&workspace_root().join(REVISION_FILE))?
        .trim()
        .to_owned())
}

pub(crate) fn run(options: &Options) -> Result<(), Error> {
    let started = Instant::now();
    let ladybird = Ladybird::locate(options.ladybird.as_deref())?;
    let revision = ladybird.revision()?;
    let pinned = pinned_revision()?;
    if revision != pinned && !options.any_revision {
        return Err(Error::Ladybird(format!(
            "Ladybird build at {} is at revision {revision}, but tgk is pinned to {pinned} \
             ({REVISION_FILE}); build that revision or pass --any-revision",
            ladybird.build.display()
        )));
    }
    let output = developer_output()?;
    let executable = build(&ladybird, &revision, &Placement::Developer { output })?;
    check_protocol(&executable)?;
    eprintln!(
        "built {} in {:.1} s (set TGK_LADYBIRD_HOST to use it with tg)",
        executable.display(),
        started.elapsed().as_secs_f64(),
    );
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Placement {
    /// Local developer build that resolves helper processes and shared libraries directly from
    /// the Ladybird build directory.
    Developer { output: PathBuf },
    /// Relocatable runtime build placed next to Ladybird's helper processes, loading libraries
    /// from `../lib` and remapping workspace source paths to `tgk`.
    Runtime {
        executable: PathBuf,
        objects: PathBuf,
    },
}

pub(crate) fn build(
    ladybird: &Ladybird,
    revision: &str,
    placement: &Placement,
) -> Result<PathBuf, Error> {
    let ninja = read(&ladybird.build.join("build.ninja"))?;
    let compile = build_variables(&ninja, COMPILE_TARGET)?;
    let link = build_variables(&ninja, LINK_TARGET)?;
    let compiler = PathBuf::from(CMakeCache::read(&ladybird.build)?.value("CMAKE_CXX_COMPILER")?);

    let (mut flags, helpers) = compile_flags(&compile)?;
    // Ladybird only defines `LADYBIRD_BINARY_PATH` for `test-web` on macOS; on Linux, helpers
    // live in `libexec` relative to the build prefix.
    let helpers = match helpers {
        Some(helpers) => helpers,
        None if cfg!(target_os = "linux") => ladybird.build.join("libexec"),
        None => {
            return Err(Error::Ladybird(
                "test-web was not compiled with LADYBIRD_BINARY_PATH".to_owned(),
            ));
        }
    };
    let sources_dir = files::root()?.join(SOURCES);
    flags.extend([
        format!("-I{}", sources_dir.display()),
        format!("-DTGK_HOST_VERSION=\"{}\"", env!("CARGO_PKG_VERSION")),
        format!("-DTGK_LADYBIRD_REVISION=\"{revision}\""),
    ]);
    let (executable, objects_dir) = match placement {
        Placement::Developer { output } => {
            flags.push(format!("-DTGK_LADYBIRD_HELPERS=\"{}\"", helpers.display()));
            (output.join(EXECUTABLE), output.join("obj"))
        }
        Placement::Runtime {
            executable,
            objects,
        } => {
            flags.push(format!(
                "-ffile-prefix-map={}=tgk",
                files::root()?.display()
            ));
            (executable.clone(), objects.clone())
        }
    };
    files::create_dir(&objects_dir)?;
    let sources: Vec<PathBuf> = files::read_dir(&sources_dir)?
        .into_iter()
        .filter(|path| path.extension().is_some_and(|extension| extension == "cpp"))
        .collect();
    eprintln!(
        "==> compiling {} host sources against Ladybird {} at {}",
        sources.len(),
        &revision[..revision.len().min(10)],
        ladybird.source.display()
    );
    let objects = compile_all(&compiler, &flags, &sources, &objects_dir)?;

    let mut libraries = variable(&link, "LINK_LIBRARIES")?;
    let mut command = Command::new(&compiler);
    if matches!(placement, Placement::Runtime { .. }) {
        // Replace build-tree rpaths with a relocatable path to the runtime's `lib` directory.
        let origin = if cfg!(target_os = "macos") {
            "@executable_path"
        } else {
            "$ORIGIN"
        };
        libraries.retain(|word| !word.starts_with("-Wl,-rpath,"));
        libraries.insert(0, format!("-Wl,-rpath,{origin}/../lib"));
        // Zero object mtimes in the debug map so Mach-O UUIDs stay deterministic across builds.
        command.env("ZERO_AR_DATE", "1");
    }
    command
        .current_dir(&ladybird.build)
        .args(variable(&link, "FLAGS")?)
        .args(variable(&link, "LINK_FLAGS")?);
    // Drop unused `test-web` libraries so startup is faster and test-only libs aren't needed in
    // packaged runtimes.
    command.arg(if cfg!(target_os = "macos") {
        "-Wl,-dead_strip_dylibs"
    } else {
        "-Wl,--as-needed"
    });
    command
        .args(&objects)
        .arg("-o")
        .arg(&executable)
        .args(variable(&link, "LINK_PATH").unwrap_or_default())
        .args(libraries);
    eprintln!("==> linking {}", executable.display());
    run_checked("linking host", &mut command)?;
    Ok(executable)
}

pub(crate) fn check_protocol(executable: &Path) -> Result<(), Error> {
    let mut check = Command::new(executable);
    check
        .arg("--check-protocol")
        .arg(workspace_root().join(protocol::VECTORS));
    run_checked("host protocol self-check", &mut check)
}

fn build_variables(ninja: &str, target: &str) -> Result<HashMap<String, String>, Error> {
    let header = format!("build {target}:");
    let mut lines = ninja.lines();
    lines
        .by_ref()
        .find(|line| line.starts_with(&header))
        .ok_or_else(|| {
            Error::Ladybird(format!(
                "build.ninja has no build rule for {target}; was Ladybird configured with tests \
                 enabled?"
            ))
        })?;
    let mut variables = HashMap::new();
    for line in lines {
        let Some(binding) = line.strip_prefix("  ") else {
            break;
        };
        let (name, value) = binding
            .split_once(" = ")
            .unwrap_or((binding.trim_end_matches(" ="), ""));
        variables.insert(name.to_owned(), unescape_ninja(value)?);
    }
    Ok(variables)
}

/// Unescapes literal `$$`, `$ `, and `$:` in ninja values. Variable references aren't supported
/// because CMake doesn't emit them in per-target bindings.
fn unescape_ninja(value: &str) -> Result<String, Error> {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some(escaped @ ('$' | ' ' | ':')) => out.push(escaped),
            other => {
                return Err(Error::Ladybird(format!(
                    "unsupported ninja escape `${}` in build.ninja",
                    other.map_or_default(String::from)
                )));
            }
        }
    }
    Ok(out)
}

fn variable(variables: &HashMap<String, String>, name: &str) -> Result<Vec<String>, Error> {
    let value = variables
        .get(name)
        .ok_or_else(|| Error::Ladybird(format!("build.ninja is missing {name} for test-web")))?;
    shell_words(value)
        .map_err(|problem| Error::Ladybird(format!("invalid {name} in build.ninja: {problem}")))
}

/// Splits a POSIX shell command string into arguments.
fn shell_words(text: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' => {
                if let Some(word) = word.take() {
                    words.push(word);
                }
            }
            '\'' => {
                let current = word.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => current.push(c),
                        None => return Err("unterminated single quote".to_owned()),
                    }
                }
            }
            '"' => {
                let current = word.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('"' | '\\' | '$' | '`')) => current.push(c),
                            Some(c) => {
                                current.push('\\');
                                current.push(c);
                            }
                            None => return Err("unterminated double quote".to_owned()),
                        },
                        Some(c) => current.push(c),
                        None => return Err("unterminated double quote".to_owned()),
                    }
                }
            }
            '\\' => match chars.next() {
                Some(c) => word.get_or_insert_with(String::new).push(c),
                None => return Err("trailing backslash".to_owned()),
            },
            c => word.get_or_insert_with(String::new).push(c),
        }
    }
    words.extend(word);
    Ok(words)
}

fn compile_flags(
    variables: &HashMap<String, String>,
) -> Result<(Vec<String>, Option<PathBuf>), Error> {
    let mut flags = Vec::new();
    let mut helpers = None;
    for name in ["DEFINES", "INCLUDES", "FLAGS"] {
        for flag in variable(variables, name)? {
            if let Some(path) = flag.strip_prefix("-DLADYBIRD_BINARY_PATH=") {
                helpers = Some(PathBuf::from(path.trim_matches('"')));
            }
            let dropped = DROPPED_FLAGS
                .iter()
                .any(|dropped| flag == *dropped || flag.starts_with(&format!("{dropped}=")));
            if !dropped {
                flags.push(flag);
            }
        }
    }
    Ok((flags, helpers))
}

fn compile_all(
    compiler: &Path,
    flags: &[String],
    sources: &[PathBuf],
    objects_dir: &Path,
) -> Result<Vec<PathBuf>, Error> {
    let jobs: Vec<(PathBuf, Command)> = sources
        .iter()
        .map(|source| {
            let object =
                objects_dir.join(source.with_extension("o").file_name().unwrap_or_default());
            let mut command = Command::new(compiler);
            command
                .args(flags)
                .arg("-c")
                .arg(source)
                .arg("-o")
                .arg(&object);
            (object, command)
        })
        .collect();
    let results: Vec<(PathBuf, String, std::io::Result<Output>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = jobs
            .into_iter()
            .map(|(object, mut command)| {
                let shown = format!("{command:?}");
                scope.spawn(move || (object, shown, command.output()))
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("compiler thread should not panic"))
            .collect()
    });
    let mut objects = Vec::new();
    let mut failure = None;
    for (object, shown, result) in results {
        let output = result.map_err(|source| Error::Spawn {
            command: compiler.display().to_string(),
            source,
        })?;
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        if !output.status.success() && failure.is_none() {
            failure = Some(Error::Failed {
                step: "compiling host".to_owned(),
                command: shown,
                status: output.status,
            });
        }
        objects.push(object);
    }
    failure.map_or(Ok(objects), Err)
}

fn run_checked(step: &str, command: &mut Command) -> Result<(), Error> {
    let status = command.status().map_err(|source| Error::Spawn {
        command: format!("{command:?}"),
        source,
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(Error::Failed {
            step: step.to_owned(),
            command: format!("{command:?}"),
            status,
        })
    }
}
