//! `cargo xtask runtime`: assembles, archives, and verifies the bundled Ladybird runtime from
//! the clean build produced by `cargo xtask ladybird`.
//!
//! Installs Ladybird's runtime component (an app bundle on macOS, an FHS prefix on Linux),
//! strips out the browser UI and UI-only libraries such as Qt, adds `tgk-ladybird-host`, signs
//! all binaries on macOS, collects third-party licenses and LGPL sources, writes a SHA-256
//! manifest, and creates deterministic tar archives. Finally, unpacks the archive and runs the
//! ECharts golden suite while verifying that no runtime process maps code outside the runtime
//! or system directories.

mod contents;
mod linux;
mod macos;

use self::contents::digest_line;
pub(crate) use self::contents::{digest_path, read_digest_file, sha256, unpack};
#[cfg(test)]
pub(crate) use self::macos::IDENTIFIER as BUNDLE_IDENTIFIER;
pub(crate) use self::macos::{codesign_step, notarize};

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tgk_ladybird::LadybirdOptions;
use tgk_ladybird::protocol::VERSION;
use tgk_ladybird::runtime::{self, ARCHIVE_EXTENSION, MANIFEST, RuntimeManifest};

use crate::files::{self, text};
use crate::host::{self, CMakeCache, Ladybird, Placement};
use crate::step::Step;
use crate::{Error, workspace_root};
use crate::{golden, ladybird};

pub(crate) const OUTPUT: &str = "target/runtime";

/// Platform-specific layout, strip flags, allowed system library prefixes, and deterministic
/// `tar` options for a bundled runtime.
#[derive(Debug)]
struct Conventions {
    executables: &'static str,
    libraries: &'static str,
    host: &'static str,
    strip: &'static [&'static str],
    system: &'static [&'static str],
    tar_create: &'static [&'static str],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Platform {
    MacOs,
    Linux,
}

impl Platform {
    pub(crate) fn current() -> Result<Self, Error> {
        if cfg!(target_os = "macos") {
            Ok(Self::MacOs)
        } else if cfg!(target_os = "linux") {
            Ok(Self::Linux)
        } else {
            Err(Error::Runtime(
                "Ladybird runtimes are only built on macOS and Linux".to_owned(),
            ))
        }
    }

    fn conventions(self) -> &'static Conventions {
        match self {
            Self::MacOs => &macos::CONVENTIONS,
            Self::Linux => &linux::CONVENTIONS,
        }
    }

    fn load_commands(self, binary: &Path) -> Result<LoadCommands, Error> {
        match self {
            Self::MacOs => macos::load_commands(binary),
            Self::Linux => linux::load_commands(binary),
        }
    }

    fn classify(self, name: &str, libraries: &Path) -> Load {
        match self {
            Self::MacOs => macos::classify(name),
            Self::Linux => linux::classify(name, libraries),
        }
    }

    fn relative(self, path: &str) -> bool {
        match self {
            Self::MacOs => path.starts_with('@'),
            Self::Linux => linux::relative(path),
        }
    }

    pub(crate) fn is_binary(self, file: &Path) -> bool {
        match self {
            Self::MacOs => macos::is_mach_o(file),
            Self::Linux => linux::is_elf(file),
        }
    }

    fn is_library(self, name: &str) -> bool {
        match self {
            Self::MacOs => Path::new(name)
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("dylib")),
            Self::Linux => {
                Path::new(name)
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("so"))
                    || name.contains(".so.")
            }
        }
    }

    fn mapped_files(self, runtime: &Path) -> Vec<String> {
        match self {
            Self::MacOs => macos::mapped_files(runtime),
            Self::Linux => linux::mapped_files(runtime),
        }
    }
}

/// Code-signing mode on macOS (unused on Linux).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Signing {
    /// Ad-hoc signing for local builds (adds `disable-library-validation` so executables can
    /// load ad-hoc signed dylibs).
    AdHoc,
    /// Developer ID signing with hardened runtime, secure timestamps, and optional Apple
    /// notarization + stapling.
    DeveloperId {
        identity: String,
        notary_profile: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct Options {
    pub(crate) signing: Signing,
}

#[derive(Debug)]
pub(crate) struct Artifacts {
    pub(crate) archive: PathBuf,
    pub(crate) sources: PathBuf,
}

impl Artifacts {
    pub(crate) fn new(output: &Path, stem: &str) -> Self {
        Self {
            archive: output.join(format!("{stem}{ARCHIVE_EXTENSION}")),
            sources: output.join(sources_name(stem)),
        }
    }
}

pub(crate) fn sources_name(stem: &str) -> String {
    format!("{stem}-sources.tar")
}

#[derive(Debug)]
struct Paths {
    output: PathBuf,
    work: PathBuf,
    installed: PathBuf,
    root: PathBuf,
}

pub(crate) fn run(options: &Options) -> Result<(), Error> {
    let platform = Platform::current()?;
    let started = Instant::now();
    let ladybird = ladybird::built()?;
    let revision = host::pinned_revision()?;
    let mut manifest = RuntimeManifest {
        version: runtime::version(&revision, &VERSION),
        platform: runtime::platform(),
        protocol: VERSION,
        host_version: env!("CARGO_PKG_VERSION").to_owned(),
        ladybird_revision: revision.clone(),
        ladybird_date: commit_date(&ladybird.source)?,
        host: platform.conventions().host.into(),
        files: Vec::new(),
    };
    let stem = manifest.archive_stem();
    let output = files::root()?.join(OUTPUT);
    let Artifacts { archive, sources } = Artifacts::new(&output, &stem);
    let work = output.join("work");
    let paths = Paths {
        installed: work.join("install"),
        root: work.join(&stem),
        output,
        work,
    };
    files::fresh(&paths.work)?;
    let dependencies = Dependencies::read(&ladybird.build)?;

    let system = put_together(&ladybird, &revision, &paths, platform, &options.signing)?;
    if platform == Platform::Linux {
        let vcpkg = dependencies.vcpkg_installed.join(&dependencies.triplet);
        linux::restore_icu_data(&paths.root, &vcpkg)?;
    }
    let ports = shipped_ports(&dependencies, &paths.root, platform)?;
    let view = vcpkg_view(&dependencies, &ports, &paths.work)?;
    licenses(
        &ladybird,
        &dependencies,
        &view,
        &paths.root,
        &manifest,
        &system,
    )?;
    check_nothing_of_this_machine(&paths.root, &dependencies, platform)?;
    // Scan before `normalize` — the manifest only records contents, symlinks, and executable bits.
    manifest.files = contents::scan(&paths.root)?;
    let json = manifest
        .to_json()
        .ok_or_else(|| Error::Runtime("runtime contains non-UTF-8 paths".to_owned()))?;
    files::write(&paths.root.join(MANIFEST), json)?;
    normalize(&paths.root, &manifest.ladybird_date, platform)?;

    pack(&paths.root, &archive, platform)?;
    let digest = write_digest(&archive)?;
    third_party_sources(
        &ladybird,
        &dependencies,
        &view,
        &paths.work,
        &sources,
        &manifest.ladybird_date,
        platform,
    )?;
    write_digest(&sources)?;
    check(
        &archive,
        &manifest,
        &paths.output,
        &forbidden(&ladybird)?,
        platform,
    )?;

    let size = |path: &Path| fs::metadata(path).map_or(0, |metadata| metadata.len());
    #[expect(
        clippy::cast_precision_loss,
        reason = "sizes in megabytes, to one decimal"
    )]
    let megabytes = |bytes: u64| bytes as f64 / 1e6;
    eprintln!(
        "\n==> built Ladybird runtime {} in {:.1} s\n{}  {:.1} MB, SHA-256 {digest} ({:.1} MB \
         unpacked, {} files)\n{}  {:.1} MB (LGPL library sources)",
        manifest.version,
        started.elapsed().as_secs_f64(),
        archive.display(),
        megabytes(size(&archive)),
        megabytes(manifest.size()),
        manifest.files.len(),
        sources.display(),
        megabytes(size(&sources)),
    );
    Ok(())
}

/// Assembles the runtime binaries, prunes UI-only libraries, verifies load paths and minimum OS
/// version, and signs/notarizes on macOS. Returns the set of system libraries linked on Linux.
fn put_together(
    ladybird: &Ladybird,
    revision: &str,
    paths: &Paths,
    platform: Platform,
    signing: &Signing,
) -> Result<BTreeSet<String>, Error> {
    Step::program(
        "installing Ladybird runtime component",
        "cmake",
        [
            "--install",
            text(&ladybird.build)?,
            "--component",
            "ladybird_Runtime",
            "--prefix",
            text(&paths.installed)?,
            "--strip",
        ],
    )
    .run(&paths.work)?;
    let loaded_by_name = match platform {
        Platform::MacOs => {
            macos::assemble(&paths.installed, &paths.root)?;
            Vec::new()
        }
        Platform::Linux => {
            let loaded_by_name = linux::loaded_by_name(&paths.installed)?;
            linux::assemble(&paths.installed, &paths.root)?;
            loaded_by_name
        }
    };
    let host = paths.root.join(platform.conventions().host);
    host::build(
        ladybird,
        revision,
        &Placement::Runtime {
            executable: host.clone(),
            objects: paths.work.join("obj"),
        },
    )?;
    Step::program(
        "stripping host binary",
        "strip",
        platform
            .conventions()
            .strip
            .iter()
            .copied()
            .chain([text(&host)?]),
    )
    .run(&paths.work)?;
    let mut commands = load_commands(&paths.root, platform)?;
    let removed = prune(&paths.root, platform, &mut commands, &loaded_by_name)?;
    eprintln!("==> pruned UI-only libraries: {}", removed.join(", "));
    let system = check_load_paths(&paths.root, platform, &commands)?;
    check_minimum_system(&paths.root, platform, &commands)?;
    if platform == Platform::Linux {
        return Ok(system);
    }
    macos::sign(
        &paths.root,
        &paths.installed.join("entitlements"),
        &paths.work,
        signing,
    )?;
    if let Signing::DeveloperId {
        notary_profile: Some(profile),
        ..
    } = signing
    {
        macos::notarize_bundle(&paths.root.join("Ladybird.app"), &paths.work, profile)?;
    }
    Ok(BTreeSet::new())
}

/// Directories that runtime processes must never map files from during verification.
fn forbidden(ladybird: &Ladybird) -> Result<Vec<PathBuf>, Error> {
    let mut forbidden = vec![ladybird.source.clone(), host::developer_output()?];
    if let Ok(checkout) = Ladybird::locate(None)
        && checkout.source != ladybird.source
    {
        forbidden.push(checkout.source);
    }
    Ok(forbidden)
}

#[derive(Debug)]
struct Dependencies {
    vcpkg_installed: PathBuf,
    triplet: String,
    vcpkg_root: PathBuf,
    cargo: String,
    rust_target: String,
    /// License of the emoji font that Ladybird bundles on Linux.
    emoji_license: Option<String>,
}

impl Dependencies {
    fn read(build: &Path) -> Result<Self, Error> {
        let cache = CMakeCache::read(build)?;
        let toolchain = Path::new(cache.value("CMAKE_TOOLCHAIN_FILE")?);
        // Expected layout: `<vcpkg_root>/scripts/buildsystems/vcpkg.cmake`.
        let vcpkg_root = toolchain
            .ancestors()
            .nth(3)
            .map(Path::to_owned)
            .ok_or_else(|| {
                Error::Runtime(format!(
                    "unexpected vcpkg toolchain path: {}",
                    toolchain.display()
                ))
            })?;
        Ok(Self {
            vcpkg_installed: cache.value("VCPKG_INSTALLED_DIR")?.into(),
            triplet: cache.value("VCPKG_TARGET_TRIPLET")?.to_owned(),
            vcpkg_root,
            cargo: cache.value("RUST_CARGO")?.to_owned(),
            rust_target: cache.value("RUST_TARGET_TRIPLE")?.to_owned(),
            emoji_license: files::read(&build.join("build.ninja"))?
                .split_once(" --noto-emoji-license ")
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .map(str::to_owned),
        })
    }
}

fn commit_date(source: &Path) -> Result<String, Error> {
    let output = Step::program(
        "reading Ladybird commit date",
        "git",
        [
            "-C",
            text(source)?,
            "show",
            "-s",
            "--format=%cd",
            "--date=format-local:%Y-%m-%dT%H:%M:%SZ",
            "HEAD",
        ],
    )
    .env("TZ", "UTC")
    .output(source)?;
    let date = output.trim();
    if date.len() == 20 {
        Ok(date.to_owned())
    } else {
        Err(Error::Runtime(format!(
            "unexpected git commit date {date:?} in {}",
            source.display()
        )))
    }
}

#[derive(Debug, Clone)]
enum Load {
    System,
    Runtime(String),
    Elsewhere(String),
}

#[derive(Debug, Default)]
struct LoadCommands {
    /// Linked libraries (for a shared library, its own soname/install name appears first).
    libraries: Vec<String>,
    rpaths: Vec<String>,
    /// Minimum OS version from `LC_BUILD_VERSION` (macOS only).
    minimum: Option<String>,
}

fn load_commands(
    root: &Path,
    platform: Platform,
) -> Result<BTreeMap<PathBuf, LoadCommands>, Error> {
    let (executables, libraries) = binaries(root, platform.conventions())?;
    executables
        .into_iter()
        .chain(libraries)
        .map(|binary| Ok((binary.clone(), platform.load_commands(&binary)?)))
        .collect()
}

fn binaries(root: &Path, conventions: &Conventions) -> Result<(Vec<PathBuf>, Vec<PathBuf>), Error> {
    let regular = |directory: &str| -> Result<Vec<PathBuf>, Error> {
        Ok(files::read_dir(&root.join(directory))?
            .into_iter()
            .filter(|path| {
                path.symlink_metadata()
                    .is_ok_and(|metadata| metadata.is_file())
            })
            .collect())
    };
    Ok((
        regular(conventions.executables)?,
        regular(conventions.libraries)?,
    ))
}

/// Removes shared libraries (and dangling symlinks) not transitively needed by any runtime
/// executable or `loaded_by_name` (`dlopen`'d) library.
fn prune(
    root: &Path,
    platform: Platform,
    commands: &mut BTreeMap<PathBuf, LoadCommands>,
    loaded_by_name: &[String],
) -> Result<Vec<String>, Error> {
    let lib = root.join(platform.conventions().libraries);
    let (executables, libraries) = binaries(root, platform.conventions())?;
    let real = |name: &str| -> Option<String> {
        let path = lib.join(name).canonicalize().ok()?;
        Some(path.file_name()?.to_string_lossy().into_owned())
    };
    let mut needed: BTreeSet<String> = loaded_by_name.iter().cloned().collect();
    let mut pending = executables;
    pending.extend(loaded_by_name.iter().map(|name| lib.join(name)));
    while let Some(binary) = pending.pop() {
        let loaded = &commands
            .get(&binary)
            .ok_or_else(|| {
                Error::Runtime(format!("{} is not part of the runtime", binary.display()))
            })?
            .libraries;
        for name in loaded {
            match platform.classify(name, &lib) {
                Load::System => {}
                Load::Runtime(library) => {
                    let library = real(&library).ok_or_else(|| {
                        Error::Runtime(format!(
                            "{} links against {name}, which is missing from the runtime",
                            binary.display()
                        ))
                    })?;
                    if needed.insert(library.clone()) {
                        pending.push(lib.join(library));
                    }
                }
                Load::Elsewhere(name) => {
                    return Err(Error::Runtime(format!(
                        "{} links against external library {name}",
                        binary.display()
                    )));
                }
            }
        }
    }
    let mut removed = Vec::new();
    for library in libraries {
        let name = library.file_name().unwrap_or_default().to_string_lossy();
        if !needed.contains(name.as_ref()) {
            removed.push(name.into_owned());
            files::remove(&library)?;
            commands.remove(&library);
        }
    }
    // Clean up symlinks whose target libraries were just removed.
    for entry in files::read_dir(&lib)? {
        if entry
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_symlink())
            && !entry.exists()
        {
            files::remove(&entry)?;
        }
    }
    Ok(removed)
}

/// Verifies that every runtime binary only references bundled or system libraries and uses
/// relative rpaths. On Linux, also checks that every system library exists in `ldconfig`.
fn check_load_paths(
    root: &Path,
    platform: Platform,
    commands: &BTreeMap<PathBuf, LoadCommands>,
) -> Result<BTreeSet<String>, Error> {
    let lib = root.join(platform.conventions().libraries);
    let mut problems = Vec::new();
    let mut system = BTreeSet::new();
    for (binary, commands) in commands {
        let shown = binary.strip_prefix(root).unwrap_or(binary).display();
        for name in &commands.libraries {
            match platform.classify(name, &lib) {
                Load::Elsewhere(name) => problems.push(format!("{shown} loads {name}")),
                Load::System => {
                    system.insert(name.clone());
                }
                Load::Runtime(_) => {}
            }
        }
        for path in &commands.rpaths {
            if !platform.relative(path) {
                problems.push(format!("{shown} has non-relative rpath {path}"));
            }
        }
    }
    if platform == Platform::Linux {
        eprintln!(
            "==> linked system libraries: {}",
            Vec::from_iter(system.iter().map(String::as_str)).join(", ")
        );
        for name in linux::unknown_to_the_system(system.iter().map(String::as_str))? {
            problems.push(format!(
                "missing library {name} (not in runtime or ldconfig cache)"
            ));
        }
    }
    if problems.is_empty() {
        Ok(system)
    } else {
        Err(Error::Runtime(format!(
            "runtime binaries have invalid load paths:\n  {}",
            problems.join("\n  ")
        )))
    }
}

/// Verifies every macOS binary targets a minimum OS version no newer than `tgk-ladybird-host`.
fn check_minimum_system(
    root: &Path,
    platform: Platform,
    commands: &BTreeMap<PathBuf, LoadCommands>,
) -> Result<(), Error> {
    let host = root.join(platform.conventions().host);
    let Some(oldest) = commands.get(&host).and_then(|host| host.minimum.as_deref()) else {
        return Ok(());
    };
    let numbers = |version: &str| -> Vec<u32> {
        version
            .split('.')
            .map(|number| number.parse().unwrap_or(u32::MAX))
            .collect()
    };
    let later: Vec<String> = commands
        .iter()
        .filter_map(|(binary, commands)| {
            let minimum = commands.minimum.as_deref()?;
            (numbers(minimum) > numbers(oldest)).then(|| {
                format!(
                    "{} requires {minimum}",
                    binary.strip_prefix(root).unwrap_or(binary).display()
                )
            })
        })
        .collect();
    if later.is_empty() {
        eprintln!("==> verified minimum macOS version: {oldest}");
        Ok(())
    } else {
        Err(Error::Runtime(format!(
            "runtime binaries require a newer macOS than host ({oldest}):\n  {}",
            later.join("\n  ")
        )))
    }
}

/// Normalizes permissions under `root` to `0755` (directories and executables) or `0644`
/// (other files), leaving symlinks unchanged.
pub(crate) fn normalize_modes(root: &Path) -> Result<Vec<PathBuf>, Error> {
    let mut paths = vec![root.to_owned()];
    paths.extend(files::walk(root)?.into_iter().map(|(path, _)| path));
    for path in &paths {
        let metadata = path.symlink_metadata().map_err(files::io("read", path))?;
        if !metadata.is_symlink() {
            let executable = metadata.is_dir() || metadata.permissions().mode() & 0o100 != 0;
            let mode = if executable { 0o755 } else { 0o644 };
            fs::set_permissions(path, fs::Permissions::from_mode(mode))
                .map_err(files::io("set permissions on", path))?;
        }
    }
    Ok(paths)
}

/// Rejects runtime files that contain local machine paths, except for vcpkg shared libraries
/// (whose upstream build systems sometimes embed build-directory paths; those are logged).
fn check_nothing_of_this_machine(
    root: &Path,
    dependencies: &Dependencies,
    platform: Platform,
) -> Result<(), Error> {
    let of_ports: BTreeSet<String> = port_libraries(dependencies, platform)?
        .into_values()
        .flatten()
        .collect();
    let (listed, refused): (Vec<PathBuf>, Vec<PathBuf>) =
        naming_this_machine(root)?.into_iter().partition(|file| {
            file.file_name()
                .is_some_and(|name| of_ports.contains(name.to_string_lossy().as_ref()))
        });
    let shown = |files: &[PathBuf]| {
        files
            .iter()
            .map(|file| {
                file.strip_prefix(root)
                    .unwrap_or(file)
                    .display()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n  ")
    };
    if !listed.is_empty() {
        eprintln!(
            "note: {} vcpkg port libraries embed local build paths:\n  {}",
            listed.len(),
            shown(&listed)
        );
    }
    if refused.is_empty() {
        Ok(())
    } else {
        Err(Error::Runtime(format!(
            "runtime files contain local machine paths:\n  {}",
            shown(&refused)
        )))
    }
}

/// Searches `root` for references to `HOME` or the workspace path (skipping short container paths
/// like `/tgk`).
pub(crate) fn naming_this_machine(root: &Path) -> Result<Vec<PathBuf>, Error> {
    let places: BTreeSet<String> = [
        std::env::var_os("HOME").map(PathBuf::from),
        Some(files::root()?),
    ]
    .into_iter()
    .flatten()
    // `/home/user` is specific enough; `/tgk` inside the Linux container is too generic.
    .filter(|path| path.components().count() > 2)
    .map(|path| path.display().to_string())
    .collect();
    if places.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec![
        "--recursive".to_owned(),
        "--files-with-matches".to_owned(),
        "--fixed-strings".to_owned(),
    ];
    args.extend(places.iter().map(|place| format!("--regexp={place}")));
    args.extend(["--".to_owned(), text(root)?.to_owned()]);
    let step = Step::program(
        format!(
            "scanning for local machine paths ({})",
            Vec::from_iter(places).join(", ")
        ),
        "grep",
        args,
    );
    eprintln!("\n==> {}", step.title());
    let output = step
        .command(root)
        .output()
        .map_err(|source| step.spawn_error(source))?;
    // grep exits 0 on matches, 1 on no matches, and >1 on errors.
    if !matches!(output.status.code(), Some(0 | 1)) {
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        return Err(step.failure(output.status));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(PathBuf::from)
        .collect())
}

/// Returns vcpkg ports that contribute to the runtime: ports with at least one shared library
/// still present after pruning, plus header-only/static ports (no shared libraries).
fn shipped_ports(
    dependencies: &Dependencies,
    root: &Path,
    platform: Platform,
) -> Result<BTreeSet<String>, Error> {
    let present: BTreeSet<String> = files::read_dir(&root.join(platform.conventions().libraries))?
        .iter()
        .filter_map(|path| Some(path.file_name()?.to_string_lossy().into_owned()))
        .collect();
    let mut shipped = BTreeSet::new();
    for (port, libraries) in port_libraries(dependencies, platform)? {
        if libraries.is_empty() || libraries.iter().any(|name| present.contains(name)) {
            shipped.insert(port);
        }
    }
    Ok(shipped)
}

fn port_libraries(
    dependencies: &Dependencies,
    platform: Platform,
) -> Result<BTreeMap<String, Vec<String>>, Error> {
    let info = dependencies.vcpkg_installed.join("vcpkg/info");
    let suffix = format!("_{}.list", dependencies.triplet);
    let lib = format!("{}/lib/", dependencies.triplet);
    let mut ports = BTreeMap::new();
    for paragraph in status_paragraphs(dependencies)? {
        let (Some(name), Some(version), None) = (
            field(&paragraph, "Package"),
            field(&paragraph, "Version"),
            field(&paragraph, "Feature"),
        ) else {
            continue;
        };
        let list = files::read(&info.join(format!("{name}_{version}{suffix}")))?;
        let libraries = list
            .lines()
            .filter_map(|line| line.strip_prefix(&lib))
            .filter(|file| !file.contains('/') && platform.is_library(file))
            .map(str::to_owned)
            .collect();
        ports.insert(name.to_owned(), libraries);
    }
    Ok(ports)
}

fn status_paragraphs(dependencies: &Dependencies) -> Result<Vec<String>, Error> {
    let status = files::read(&dependencies.vcpkg_installed.join("vcpkg/status"))?;
    Ok(status
        .split("\n\n")
        .filter(|paragraph| {
            field(paragraph, "Architecture") == Some(dependencies.triplet.as_str())
                && field(paragraph, "Status") == Some("install ok installed")
        })
        .map(str::to_owned)
        .collect())
}

fn field<'a>(paragraph: &'a str, name: &str) -> Option<&'a str> {
    paragraph
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
}

/// Creates a filtered vcpkg tree containing only `ports` so Ladybird's license script only
/// reports licenses and LGPL sources for libraries actually shipped in the runtime.
fn vcpkg_view(
    dependencies: &Dependencies,
    ports: &BTreeSet<String>,
    work: &Path,
) -> Result<PathBuf, Error> {
    let view = work.join("vcpkg-view");
    files::create_dir(&view.join("vcpkg"))?;
    let kept: Vec<String> = status_paragraphs(dependencies)?
        .into_iter()
        .filter(|paragraph| field(paragraph, "Package").is_some_and(|name| ports.contains(name)))
        .collect();
    files::write(&view.join("vcpkg/status"), kept.join("\n\n") + "\n")?;
    let installed = &dependencies.vcpkg_installed;
    files::link(&installed.join("vcpkg/info"), &view.join("vcpkg/info"))?;
    files::link(
        &installed.join(&dependencies.triplet),
        &view.join(&dependencies.triplet),
    )?;
    Ok(view)
}

fn licenses(
    ladybird: &Ladybird,
    dependencies: &Dependencies,
    view: &Path,
    root: &Path,
    manifest: &RuntimeManifest,
    system: &BTreeSet<String>,
) -> Result<(), Error> {
    files::copy(&workspace_root().join("LICENSE"), &root.join("LICENSE"))?;
    let licenses = root.join("LICENSES.txt");
    license_script(
        "collecting runtime licenses",
        ladybird,
        dependencies,
        view,
        &[
            "--output",
            text(&licenses)?,
            "--cargo",
            &dependencies.cargo,
            "--rust-target",
            &dependencies.rust_target,
        ],
    )?
    .run(&ladybird.source)?;
    let lgpl = lgpl_libraries(&files::read(&licenses)?);
    files::write(&root.join("README"), readme(manifest, &lgpl, system))
}

fn license_script(
    title: &str,
    ladybird: &Ladybird,
    dependencies: &Dependencies,
    view: &Path,
    args: &[&str],
) -> Result<Step, Error> {
    let script = ladybird.source.join("Meta/generate-licenses.py");
    let mut all = vec![
        text(&script)?,
        "--source-dir",
        text(&ladybird.source)?,
        "--vcpkg-installed-dir",
        text(view)?,
        "--vcpkg-triplet",
        &dependencies.triplet,
    ];
    if let Some(license) = &dependencies.emoji_license {
        all.extend(["--noto-emoji-license", license]);
    }
    all.extend_from_slice(args);
    Ok(Step::program(title, "python3", all))
}

fn lgpl_libraries(licenses: &str) -> Vec<String> {
    let mut lines = licenses
        .lines()
        .skip_while(|line| !line.contains("under the GNU Lesser General Public License"))
        .skip(1);
    // Skip the blank line between the heading and the indented library list.
    let _ = lines.next();
    lines
        .map_while(|line| line.strip_prefix("  "))
        .map(str::to_owned)
        .collect()
}

fn readme(manifest: &RuntimeManifest, lgpl: &[String], system: &BTreeSet<String>) -> String {
    let date = manifest
        .ladybird_date
        .split('T')
        .next()
        .unwrap_or(&manifest.ladybird_date);
    let mut paragraphs = vec![
        format!(
            "tgk Ladybird runtime {} ({})",
            manifest.version, manifest.platform
        ),
        format!(
            "Bundled Ladybird helper processes, shared libraries, and resources built from \
             Ladybird commit {} ({date}), together with tgk-ladybird-host {} (tgk protocol {}). \
             tgk uses this runtime to render web pages, charts, and images. Release packages \
             bundle it automatically; to use it with another tg build, set TGK_LADYBIRD_HOST to \
             {}.",
            manifest.ladybird_revision,
            manifest.host_version,
            manifest.protocol,
            manifest.host.display()
        ),
        "manifest.json lists every file in this runtime along with its size and SHA-256 digest."
            .to_owned(),
    ];
    if !system.is_empty() {
        paragraphs.extend([
            "This runtime dynamically links against the following system libraries (standard on \
             desktop Linux) and uses your system fonts (via fontconfig) and CA certificates:"
                .to_owned(),
            list(system),
        ]);
    }
    paragraphs.extend([
        "LICENSE is tgk's MIT license covering tgk-ladybird-host. LICENSES.txt contains \
         Ladybird's license and the licenses for all third-party software bundled in this runtime."
            .to_owned(),
    ]);
    if lgpl.is_empty() {
        paragraphs.push("No LGPL-licensed libraries are bundled in this runtime.".to_owned());
    } else {
        paragraphs.extend([
            "The following dynamically linked libraries are licensed under the GNU Lesser General \
             Public License:"
                .to_owned(),
            list(lgpl),
            format!(
                "Their corresponding source code is published alongside this runtime in {}, \
                 containing the unmodified upstream source archives and the vcpkg port \
                 definitions and patches used to build them.",
                sources_name(&manifest.archive_stem())
            ),
        ]);
    }
    text_of(&paragraphs)
}

fn list<'a>(items: impl IntoIterator<Item = &'a String>) -> String {
    items
        .into_iter()
        .map(|item| format!("  {item}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Formats paragraphs wrapped at 80 columns, preserving pre-indented list blocks as-is.
pub(crate) fn text_of(paragraphs: &[String]) -> String {
    paragraphs
        .iter()
        .map(|paragraph| wrap(paragraph, 80))
        .collect::<Vec<_>>()
        .join("\n\n")
        + "\n"
}

fn wrap(paragraph: &str, width: usize) -> String {
    if paragraph.starts_with(' ') {
        return paragraph.to_owned();
    }
    let mut lines: Vec<String> = Vec::new();
    for word in paragraph.split_whitespace() {
        match lines.last_mut() {
            Some(line) if line.len() + 1 + word.len() <= width => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(word.to_owned()),
        }
    }
    lines.join("\n")
}

/// Normalizes permissions, clears macOS extended attributes, and stamps all mtimes to `date` so
/// identical files produce identical tarballs.
fn normalize(root: &Path, date: &str, platform: Platform) -> Result<(), Error> {
    let paths = normalize_modes(root)?;
    for chunk in paths.chunks(256) {
        let chunk = chunk
            .iter()
            .map(|path| text(path))
            .collect::<Result<Vec<_>, _>>()?;
        if platform == Platform::MacOs {
            Step::program(
                "clearing extended attributes",
                "xattr",
                ["-c"].into_iter().chain(chunk.iter().copied()),
            )
            .quiet(root)?;
        }
        Step::program(
            "normalizing file timestamps",
            "touch",
            ["-h", "-d", date].into_iter().chain(chunk.iter().copied()),
        )
        .quiet(root)?;
    }
    Ok(())
}

/// Packs `directory` into a deterministic tar archive (gzipped without header timestamp/name if
/// `archive` ends in `.gz`).
pub(crate) fn pack(directory: &Path, archive: &Path, platform: Platform) -> Result<(), Error> {
    let (Some(base), Some(name)) = (directory.parent(), directory.file_name()) else {
        return Err(Error::Runtime(format!(
            "cannot pack directory {}",
            directory.display()
        )));
    };
    let mut paths = format!("{}\n", name.display());
    for (path, _) in files::walk(directory)? {
        let _ = writeln!(
            paths,
            "{}",
            path.strip_prefix(base).unwrap_or(&path).display()
        );
    }
    let list = base.join(format!("{}.paths", name.display()));
    files::write(&list, paths)?;
    let compressed = archive
        .extension()
        .is_some_and(|extension| extension == "gz");
    let mut args = platform.conventions().tar_create.to_vec();
    args.extend([
        "-f",
        if compressed { "-" } else { text(archive)? },
        "-T",
        text(&list)?,
    ]);
    let tar = Step::program(format!("packing {}", name.display()), "tar", args)
        .env("COPYFILE_DISABLE", "1");
    if !compressed {
        return tar.run(base).map(drop);
    }
    let gzip = Step::program("compressing archive", "gzip", ["-n"]);
    eprintln!(
        "\n==> {}\n$ {tar} | {gzip} > {}",
        tar.title(),
        archive.display()
    );
    let output = File::create(archive).map_err(files::io("create", archive))?;
    let mut packer = tar
        .command(base)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|source| tar.spawn_error(source))?;
    // Always reap `tar` even if `gzip` fails to spawn.
    let compressor = gzip
        .command(base)
        .stdin(packer.stdout.take().map_or_else(Stdio::null, Stdio::from))
        .stdout(output)
        .status();
    let tar_status = packer.wait().map_err(|source| tar.spawn_error(source))?;
    let compressor = compressor.map_err(|source| gzip.spawn_error(source))?;
    if !tar_status.success() {
        return Err(tar.failure(tar_status));
    }
    if !compressor.success() {
        return Err(gzip.failure(compressor));
    }
    Ok(())
}

pub(crate) fn write_digest(file: &Path) -> Result<String, Error> {
    let digest = sha256(file)?;
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    files::write(&digest_path(file), digest_line(&digest, &name))?;
    Ok(digest)
}

/// Generates the LGPL third-party source archive via Ladybird's license script, then unpacks,
/// normalizes timestamps, and repacks it so the outer archive is deterministic.
fn third_party_sources(
    ladybird: &Ladybird,
    dependencies: &Dependencies,
    view: &Path,
    work: &Path,
    archive: &Path,
    date: &str,
    platform: Platform,
) -> Result<(), Error> {
    let bundle = work.join("sources.tar");
    license_script(
        "collecting LGPL library sources",
        ladybird,
        dependencies,
        view,
        &[
            "--vcpkg-root",
            text(&dependencies.vcpkg_root)?,
            "--third-party-sources",
            text(&bundle)?,
        ],
    )?
    .run(&ladybird.source)?;
    let sources = work.join(archive.file_stem().unwrap_or_default());
    files::fresh(&sources)?;
    Step::program(
        "unpacking source archives",
        "tar",
        ["-xf", text(&bundle)?, "-C", text(&sources)?],
    )
    .quiet(work)?;
    normalize(&sources, date, platform)?;
    pack(&sources, archive, platform)
}

/// Unpacks `archive` into a fresh directory, verifies the manifest and host handshake, and runs
/// the ECharts golden suite while sampling mapped files to confirm runtime isolation.
fn check(
    archive: &Path,
    manifest: &RuntimeManifest,
    output: &Path,
    forbidden: &[PathBuf],
    platform: Platform,
) -> Result<(), Error> {
    let directory = output.join("check");
    files::fresh(&directory)?;
    eprintln!("==> unpacking {}", archive.display());
    let unpacked = unpack(archive, &directory)?;
    if unpacked.manifest != *manifest {
        return Err(Error::Runtime(format!(
            "{} manifest does not match built runtime {}",
            archive.display(),
            manifest.version
        )));
    }
    // Always launch the unpacked copy, never the staging tree: macOS can lock Developer ID
    // bundles against post-launch modifications such as timestamp normalization.
    let hello = LadybirdOptions::new()
        .host(Some(unpacked.host()))
        .check()
        .map_err(|error| Error::Runtime(format!("runtime host failed to start: {error}")))?;
    if (
        &hello.protocol,
        &hello.ladybird_revision,
        &hello.host_version,
    ) != (
        &manifest.protocol,
        &manifest.ladybird_revision,
        &manifest.host_version,
    ) {
        return Err(Error::Runtime(format!(
            "runtime host handshake does not match manifest (got protocol {}, Ladybird {}, \
             host {})",
            hello.protocol, hello.ladybird_revision, hello.host_version
        )));
    }
    host::check_protocol(&unpacked.host())?;
    let suite = golden::suite("ECharts golden suite (bundled runtime)", &unpacked.host())?;
    suite.announce();
    let child = suite
        .command(workspace_root())
        .spawn()
        .map_err(|source| suite.spawn_error(source))?;
    let (status, mapped) = watch(child, &unpacked.directory, platform);
    let status = status.map_err(|source| suite.spawn_error(source))?;
    if !status.success() {
        return Err(suite.failure(status));
    }
    if mapped.is_empty() {
        return Err(Error::Runtime(
            "no runtime processes were observed while running the golden suite".to_owned(),
        ));
    }
    let report = Mappings::sort(&mapped, &unpacked.directory, forbidden, platform);
    eprintln!(
        "==> mapped files observed: {} runtime binaries, {} system libraries, {} data/cache files",
        report.runtime, report.system, report.data
    );
    if report.problems.is_empty() {
        Ok(())
    } else {
        Err(Error::Runtime(format!(
            "runtime processes mapped disallowed files:\n  {}",
            report.problems.join("\n  ")
        )))
    }
}

#[derive(Debug, Default)]
struct Mappings {
    runtime: usize,
    system: usize,
    data: usize,
    problems: Vec<String>,
}

impl Mappings {
    fn sort(
        mapped: &BTreeSet<String>,
        runtime: &Path,
        forbidden: &[PathBuf],
        platform: Platform,
    ) -> Self {
        let mut sorted = Self::default();
        for path in mapped {
            let file = Path::new(path);
            if let Some(directory) = forbidden
                .iter()
                .find(|directory| file.starts_with(directory))
            {
                sorted
                    .problems
                    .push(format!("{path} (inside forbidden {})", directory.display()));
            } else if !platform.is_binary(file) {
                sorted.data += 1;
            } else if file.starts_with(runtime) {
                sorted.runtime += 1;
            } else if platform
                .conventions()
                .system
                .iter()
                .any(|prefix| path.starts_with(prefix))
            {
                sorted.system += 1;
            } else {
                sorted
                    .problems
                    .push(format!("{path} (external binary outside runtime/system)"));
            }
        }
        sorted
    }
}

/// Polls mapped files of processes launched from `runtime` every 250 ms until `child` exits.
fn watch(
    mut child: Child,
    runtime: &Path,
    platform: Platform,
) -> (std::io::Result<ExitStatus>, BTreeSet<String>) {
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let sampler = scope.spawn(|| {
            let mut seen = BTreeSet::new();
            while !done.load(Ordering::Relaxed) {
                seen.extend(platform.mapped_files(runtime));
                std::thread::sleep(Duration::from_millis(250));
            }
            seen
        });
        let status = child.wait();
        done.store(true, Ordering::Relaxed);
        (status, sampler.join().unwrap_or_default())
    })
}
