//! `cargo xtask package`: builds and verifies release packages containing `tg` and the bundled
//! Ladybird runtime produced by `cargo xtask runtime`.
//!
//! Each package is laid out as a self-contained prefix (`bin/tg`, `libexec/tgk/runtime`, shell
//! completions under `share/`, `LICENSE`, and `README`), built with source paths remapped so
//! local machine paths do not leak into binaries.
//!
//! On macOS this produces a signed (and optionally notarized) zip and a Homebrew cask; on Linux
//! it produces a `.tar.gz` and a `.deb` package. Every artifact gets a `.sha256` file alongside
//! it, along with the runtime's LGPL source archive. The zip or `.tar.gz` is unpacked into a clean
//! directory (and quarantined on macOS when notarized) to verify `tg` end-to-end as users receive
//! it.

mod linux;
mod macos;

use std::fs;
use std::path::{Path, PathBuf};

use tgk_ladybird::Origin;
use tgk_ladybird::protocol::VERSION;
use tgk_ladybird::runtime::{self as ladybird_runtime, BUNDLED, RuntimeManifest};

use crate::files::{self, text};
use crate::runtime::{self, Artifacts, Platform, Signing, Tools};
use crate::step::Step;
use crate::{Error, host};

pub(crate) const OUTPUT: &str = "target/package";

const COMPLETIONS: [(&str, &str); 3] = [
    ("zsh", "share/zsh/site-functions/_tg"),
    ("bash", "share/bash-completion/completions/tg"),
    ("fish", "share/fish/vendor_completions.d/tg.fish"),
];

const HOMEPAGE: &str = "https://www.tgk.dev";
const REPOSITORY: &str = "https://github.com/terminal-graphics/tgk";

/// Sample chart spec used to verify the packaged `tg` binary end-to-end.
const CHART: &str = r#"{"animation": false, "xAxis": {"type": "category", "data": ["a", "b", "c"]}, "yAxis": {"type": "value"}, "series": [{"type": "bar", "data": [1, 3, 2]}]}"#;

#[derive(Debug, Clone)]
pub(crate) struct Options {
    pub(crate) signing: Signing,
}

#[derive(Debug)]
struct Paths {
    output: PathBuf,
    work: PathBuf,
    package: PathBuf,
    name: String,
}

pub(crate) fn run(options: &Options) -> Result<(), Error> {
    let platform = Platform::current()?;
    let root = files::root()?;
    let output = root.join(OUTPUT);
    let name = format!(
        "tgk-{}-{}",
        env!("CARGO_PKG_VERSION"),
        ladybird_runtime::platform()
    );
    let work = output.join("work");
    let paths = Paths {
        package: work.join(&name),
        name,
        output,
        work,
    };
    files::fresh(&paths.work)?;
    let artifacts = runtime_artifacts(&root)?;

    let tg = paths.package.join("bin/tg");
    files::create_dir(&paths.package.join("bin"))?;
    files::copy(&build_tg(&root, &paths.output)?, &tg)?;
    if platform == Platform::MacOs {
        macos::sign_tg(&tg, &options.signing, &paths.work)?;
    }
    eprintln!("\n==> unpacking Ladybird runtime into package");
    let carried = paths.package.join(BUNDLED);
    let into = carried.parent().unwrap_or(&paths.package);
    files::create_dir(into)?;
    let mut runtime = runtime::unpack(&artifacts.archive, into, &Tools::default())?;
    files::rename(&runtime.directory, &carried)?;
    runtime.directory = carried;
    if let Signing::DeveloperId { notary_profile, .. } = &options.signing {
        let bundle = runtime.directory.join("Ladybird.app");
        macos::check_signed_alike(&tg, &bundle, notary_profile.is_some())?;
        if let Some(profile) = notary_profile {
            // The runtime bundle was already notarized during `cargo xtask runtime`; only `tg`
            // still needs notarization here.
            runtime::notarize(&tg, profile, &paths.work)?;
        }
    }
    completions(&tg, &paths.package)?;
    files::copy(&root.join("LICENSE"), &paths.package.join("LICENSE"))?;
    files::write(
        &paths.package.join("README"),
        readme(
            platform,
            &runtime.manifest.version,
            &runtime::sources_name(&runtime.manifest.archive_stem()),
        ),
    )?;
    check_nothing_of_this_machine(&paths.package)?;

    let notarized = matches!(
        options.signing,
        Signing::DeveloperId {
            notary_profile: Some(_),
            ..
        }
    );
    let (archive, digest) = archive(&paths, platform, &runtime.manifest, notarized)?;
    let mut made = vec![archive];
    match platform {
        Platform::MacOs => {
            let cask = paths.output.join("tgk.rb");
            let template = files::read(&root.join(macos::CASK))?;
            files::write(
                &cask,
                macos::cask_for(&template, env!("CARGO_PKG_VERSION"), &digest)?,
            )?;
            made.push(cask);
        }
        Platform::Linux => made.push(linux::debian_package(&paths, &root)?),
    }
    // Distribute the runtime's LGPL source archive alongside every package.
    for file in [
        artifacts.sources.clone(),
        runtime::digest_path(&artifacts.sources),
    ] {
        let copy = paths.output.join(file.file_name().unwrap_or_default());
        files::copy(&file, &copy)?;
        made.push(copy);
    }
    eprintln!(
        "\n==> packaged tgk {} for {}",
        env!("CARGO_PKG_VERSION"),
        ladybird_runtime::platform()
    );
    for file in &made {
        eprintln!("{}", file.display());
    }
    Ok(())
}

fn runtime_artifacts(root: &Path) -> Result<Artifacts, Error> {
    let revision = host::pinned_revision()?;
    let stem = ladybird_runtime::archive_stem(
        &ladybird_runtime::version(&revision, &VERSION),
        &ladybird_runtime::platform(),
    );
    let artifacts = Artifacts::new(&root.join(runtime::OUTPUT), &stem);
    as_made(&artifacts.archive)?;
    as_made(&artifacts.sources)?;
    Ok(artifacts)
}

fn as_made(file: &Path) -> Result<(), Error> {
    let remake = |problem: String| {
        Error::Runtime(format!("{problem}; rebuild it with `cargo xtask runtime`"))
    };
    if !file.is_file() {
        return Err(remake(format!("{} is missing", file.display())));
    }
    let beside = runtime::digest_path(file);
    let Some(written) = runtime::read_digest_file(&beside)? else {
        return Err(remake(format!(
            "missing digest file for {}",
            file.display()
        )));
    };
    let digest = Tools::default().sha256(file)?;
    if digest == written {
        Ok(())
    } else {
        Err(remake(format!(
            "{} failed SHA-256 verification: got {digest}, expected {written} from {}",
            file.display(),
            beside.display()
        )))
    }
}

/// Builds a release `tg` binary in a dedicated target directory with workspace and `CARGO_HOME`
/// paths remapped so local machine paths don't appear in the binary.
fn build_tg(root: &Path, output: &Path) -> Result<PathBuf, Error> {
    let target = output.join("cargo");
    let flags = [
        format!("--remap-path-prefix={}=tgk", root.display()),
        format!("--remap-path-prefix={}=cargo", cargo_home()?.display()),
    ];
    Step::cargo(
        "building release tg binary",
        ["build", "--release", "--locked", "--package", "tg"],
    )
    .env("CARGO_TARGET_DIR", text(&target)?)
    // Cargo uses ASCII unit separator (0x1f) to split encoded rustflags safely around spaces.
    .env("CARGO_ENCODED_RUSTFLAGS", flags.join("\u{1f}"))
    .run(root)?;
    Ok(target.join("release/tg"))
}

/// Runs `tg` in a scrubbed environment (`env -i`) with only `HOME` and `/usr/bin:/bin` so
/// developer env vars like `TGK_LADYBIRD_HOST` cannot interfere.
fn tg_step(title: &str, tg: &Path, home: &Path, args: &[&str]) -> Result<Step, Error> {
    let home = format!("HOME={}", text(home)?);
    let mut all = vec!["-i", &home, "PATH=/usr/bin:/bin", text(tg)?];
    all.extend_from_slice(args);
    Ok(Step::program(title.to_owned(), "env", all))
}

fn cargo_home() -> Result<PathBuf, Error> {
    std::env::var_os("CARGO_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".cargo")))
        .ok_or_else(|| Error::Runtime("neither CARGO_HOME nor HOME is set".to_owned()))
}

fn completions(tg: &Path, package: &Path) -> Result<(), Error> {
    for (shell, path) in COMPLETIONS {
        let style = format!("--bpaf-complete-style-{shell}");
        let script = tg_step(
            &format!("generating {shell} completions"),
            tg,
            package,
            &[&style],
        )?
        .output(package)?;
        let file = package.join(path);
        if let Some(directory) = file.parent() {
            files::create_dir(directory)?;
        }
        files::write(&file, script)?;
    }
    Ok(())
}

fn readme(platform: Platform, runtime: &str, sources: &str) -> String {
    let name = match (platform, std::env::consts::ARCH) {
        (Platform::MacOs, _) => "macOS on Apple Silicon",
        (Platform::Linux, "aarch64") => "Linux on 64-bit ARM",
        (Platform::Linux, _) => "Linux on x86-64",
    };
    let mut paragraphs = vec![
        format!("tgk {} ({name})", env!("CARGO_PKG_VERSION")),
        format!(
            "tg renders images, web pages, and charts in terminals that support the \
             Terminal Graphics Protocol, and includes a full-screen terminal browser: {HOMEPAGE}"
        ),
        format!(
            "bin/tg is the tg executable. {BUNDLED} contains the bundled Ladybird runtime \
             ({runtime}), which tg finds automatically and uses to render web pages, charts, and \
             non-PNG images. Shell completions for zsh, bash, and fish are under share/."
        ),
    ];
    if platform == Platform::Linux {
        paragraphs.push(format!(
            "On Linux, the runtime links against standard desktop system libraries and uses your \
             system fonts and CA certificates. See {BUNDLED}/README for the full list."
        ));
    }
    paragraphs.push(format!(
        "LICENSE contains tgk's MIT license, and `tg --licenses` prints the licenses for all \
         Rust crates built into tg. The bundled runtime includes its own LICENSE, LICENSES.txt, \
         and README. Source code for the runtime's LGPL libraries is published alongside this \
         release in {sources} at {REPOSITORY}/releases."
    ));
    runtime::text_of(&paragraphs)
}

fn check_nothing_of_this_machine(package: &Path) -> Result<(), Error> {
    let runtime = package.join(BUNDLED);
    let refused: Vec<String> = runtime::naming_this_machine(package)?
        .iter()
        .filter(|file| !file.starts_with(&runtime))
        .map(|file| file.display().to_string())
        .collect();
    if refused.is_empty() {
        Ok(())
    } else {
        Err(Error::Runtime(format!(
            "package files contain local machine paths:\n  {}",
            refused.join("\n  ")
        )))
    }
}

fn archive(
    paths: &Paths,
    platform: Platform,
    manifest: &RuntimeManifest,
    notarized: bool,
) -> Result<(PathBuf, String), Error> {
    type Pack = fn(&Path, &Path, &Path, &Path) -> Result<(), Error>;
    let (extension, pack): (&str, Pack) = match platform {
        Platform::MacOs => ("zip", macos::zip),
        Platform::Linux => ("tar.gz", linux::tarball),
    };
    let archive = paths.output.join(format!("{}.{extension}", paths.name));
    if archive.exists() {
        files::remove(&archive)?;
    }
    let unpacked = paths.work.join("check");
    files::fresh(&unpacked)?;
    pack(&paths.package, &archive, &unpacked, &paths.work)?;
    let package = unpacked.join(&paths.name);
    if notarized {
        macos::quarantine(&unpacked, &paths.work)?;
        macos::await_gatekeeper(&package.join("bin/tg"), &paths.work)?;
    }
    check_as_users_get_it(&package, manifest, &paths.work)?;
    let digest = runtime::write_digest(&archive)?;
    Ok((archive, digest))
}

fn check_as_users_get_it(
    package: &Path,
    manifest: &RuntimeManifest,
    work: &Path,
) -> Result<(), Error> {
    let tg = package.join("bin/tg");
    let home = work.join("home");
    files::fresh(&home)?;
    let chart = work.join("chart.json");
    files::write(&chart, CHART)?;
    let picture = work.join("chart.png");
    let run = |title: &str, args: &[&str]| -> Result<String, Error> {
        let step = tg_step(title, &tg, &home, args)?;
        step.announce();
        step.output(work)
    };
    let found = run(
        "checking bundled runtime discovery via `tg --runtime`",
        &["--runtime"],
    )?;
    eprint!("{found}");
    let described = found.lines().next().unwrap_or_default();
    let carried = Origin::Bundled {
        version: manifest.version.clone(),
    };
    let expected = [
        format!("host {} ({carried})", manifest.host_version),
        format!(
            "Ladybird {}",
            ladybird_runtime::short_revision(&manifest.ladybird_revision)
        ),
        format!("protocol {}", manifest.protocol),
    ];
    if !expected
        .iter()
        .all(|part| described.contains(part.as_str()))
    {
        return Err(Error::Runtime(format!(
            "packaged tg did not pick up bundled runtime {} as expected; `tg --runtime` reported: \
             {described}",
            manifest.version
        )));
    }
    run(
        "rendering a test chart with the packaged binary",
        &["chart", "--output", text(&picture)?, text(&chart)?],
    )?;
    let png = fs::read(&picture).map_err(files::io("read", &picture))?;
    if !png.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(Error::Runtime(format!(
            "{} is not a valid PNG image",
            picture.display()
        )));
    }
    eprintln!("rendered {} ({} bytes)", picture.display(), png.len());
    Ok(())
}
