//! Linux packaging: `.tar.gz` archive and `.deb` package.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use tgk_ladybird::runtime::BUNDLED;

use super::{COMPLETIONS, HOMEPAGE, Paths, REPOSITORY};
use crate::Error;
use crate::files::{self, text};
use crate::runtime::{self, Platform};
use crate::step::Step;

const MAINTAINER: &str = "tgk <packages@tgk.dev>";

/// Non-library runtime dependencies required by Ladybird for TLS verification and text rendering.
const DEBIAN_DEPENDS: &str = "ca-certificates, fontconfig-config, fonts-liberation2";

/// `topgit` also installs a `/usr/bin/tg` binary.
const DEBIAN_CONFLICTS: &str = "topgit";

pub(super) fn tarball(
    package: &Path,
    tarball: &Path,
    unpacked: &Path,
    work: &Path,
) -> Result<(), Error> {
    runtime::pack(package, tarball, Platform::Linux)?;
    Step::program(
        "unpacking tarball for verification",
        "tar",
        ["-xzf", text(tarball)?, "-C", text(unpacked)?],
    )
    .run(work)
    .map(drop)
}

/// Builds a `.deb` package laid out under `/usr` (`/usr/bin/tg`, `/usr/libexec/tgk/runtime`,
/// shell vendor completions, `/usr/share/doc/tgk/copyright`), computes shared library
/// dependencies via `dpkg-shlibdeps`, and writes its `.sha256` digest file.
pub(super) fn debian_package(paths: &Paths, root: &Path) -> Result<PathBuf, Error> {
    let tree = paths.work.join("debian");
    files::fresh(&tree)?;
    let usr = tree.join("usr");
    files::create_dir(&usr.join("bin"))?;
    files::copy(&paths.package.join("bin/tg"), &usr.join("bin/tg"))?;
    let runtime = usr.join(BUNDLED);
    if let Some(directory) = runtime.parent() {
        files::create_dir(directory)?;
    }
    for (shell, path) in COMPLETIONS {
        // Debian's zsh reads vendor completions from `vendor-completions` instead of `site-functions`.
        let target = if shell == "zsh" {
            "share/zsh/vendor-completions/_tg"
        } else {
            path
        };
        let file = usr.join(target);
        if let Some(directory) = file.parent() {
            files::create_dir(directory)?;
        }
        files::copy(&paths.package.join(path), &file)?;
    }
    let doc = usr.join("share/doc/tgk");
    files::create_dir(&doc)?;
    files::write(
        &doc.join("copyright"),
        copyright(&files::read(&root.join("LICENSE"))?)?,
    )?;
    runtime::normalize_modes(&tree)?;
    // Hard-link the already-verified runtime files instead of duplicating hundreds of megabytes.
    Step::program(
        "hard-linking runtime into Debian staging tree",
        "cp",
        ["-al", text(&paths.package.join(BUNDLED))?, text(&runtime)?],
    )
    .run(&paths.work)?;
    let architecture = Step::program(
        "detecting Debian architecture",
        "dpkg",
        ["--print-architecture"],
    )
    .output(&paths.work)?
    .trim()
    .to_owned();
    let libraries = shared_library_depends(&tree, &paths.work)?;
    let control = control(
        &architecture,
        &[libraries.as_str(), DEBIAN_DEPENDS],
        installed_size(&tree)?,
    );
    files::create_dir(&tree.join("DEBIAN"))?;
    files::write(&tree.join("DEBIAN/control"), &control)?;
    eprint!("\n==> Debian control file\n{control}");
    let deb = paths.output.join(format!(
        "tgk_{}-1_{architecture}.deb",
        env!("CARGO_PKG_VERSION")
    ));
    // Max xz compression saves several MB on download at the cost of a slightly slower build.
    Step::program(
        "building Debian package",
        "dpkg-deb",
        [
            "--root-owner-group",
            "-Zxz",
            "-z9",
            "--build",
            text(&tree)?,
            text(&deb)?,
        ],
    )
    .run(&paths.work)?;
    Step::program(
        "verifying Debian package contents",
        "dpkg-deb",
        ["--contents", text(&deb)?],
    )
    .quiet(&paths.work)?;
    runtime::write_digest(&deb)?;
    Ok(deb)
}

fn shared_library_depends(tree: &Path, work: &Path) -> Result<String, Error> {
    let mut binaries = Vec::new();
    let mut private = BTreeSet::new();
    for (path, metadata) in files::walk(tree)? {
        if metadata.is_file() && Platform::Linux.is_binary(&path) {
            if let Some(directory) = path.parent() {
                private.insert(directory.to_owned());
            }
            binaries.push(path);
        }
    }
    // `dpkg-shlibdeps` expects a minimal `debian/control` file in its working directory.
    let source = work.join("shlibdeps");
    files::create_dir(&source.join("debian"))?;
    files::write(
        &source.join("debian/control"),
        "Source: tgk\n\nPackage: tgk\nArchitecture: any\n",
    )?;
    let mut args = vec!["-O".to_owned(), "--ignore-missing-info".to_owned()];
    args.extend(
        private
            .iter()
            .map(|directory| format!("-l{}", directory.display())),
    );
    for binary in &binaries {
        args.push(text(binary)?.to_owned());
    }
    let printed = Step::program(
        "computing shared library dependencies",
        "dpkg-shlibdeps",
        args,
    )
    .output(&source)?;
    printed
        .lines()
        .find_map(|line| line.strip_prefix("shlibs:Depends="))
        .map(str::to_owned)
        .ok_or_else(|| {
            Error::Runtime(format!(
                "dpkg-shlibdeps did not emit shlibs:Depends (output: {printed:?})"
            ))
        })
}

/// Computes Debian `Installed-Size` in KiB (each non-directory entry rounded up to 1 KiB).
fn installed_size(tree: &Path) -> Result<u64, Error> {
    Ok(files::walk(tree)?
        .iter()
        .filter(|(_, metadata)| !metadata.is_dir())
        .map(|(_, metadata)| metadata.len().div_ceil(1024).max(1))
        .sum())
}

fn control(architecture: &str, depends: &[&str], size: u64) -> String {
    let depends: Vec<&str> = depends
        .iter()
        .copied()
        .filter(|depends| !depends.is_empty())
        .collect();
    let mut control = String::new();
    let _ = write!(
        control,
        "Package: tgk\n\
         Version: {}-1\n\
         Architecture: {architecture}\n\
         Maintainer: {MAINTAINER}\n\
         Installed-Size: {size}\n\
         Depends: {}\n\
         Conflicts: {DEBIAN_CONFLICTS}\n\
         Section: graphics\n\
         Priority: optional\n\
         Homepage: {HOMEPAGE}\n\
         Description: Render images, web pages, and charts in the terminal\n \
         tg renders images, web pages, and charts in terminals supporting the\n \
         Terminal Graphics Protocol, and includes a full-screen browser. Web\n \
         rendering is powered by the bundled Ladybird runtime.\n",
        env!("CARGO_PKG_VERSION"),
        depends.join(", "),
    );
    control
}

fn copyright(license: &str) -> Result<String, Error> {
    let holder = license
        .lines()
        .find_map(|line| line.strip_prefix("Copyright (c) "))
        .ok_or_else(|| Error::Runtime("LICENSE is missing a copyright holder line".to_owned()))?;
    let mut text = format!(
        "Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/\n\
         Upstream-Name: tgk\n\
         Source: {REPOSITORY}\n\
         \n\
         Files: *\n\
         Copyright: {holder}\n\
         License: MIT\n\
         Comment: Run `tg --licenses` for the licenses of all Rust crates built into tg.\n\
         \n\
         Files: usr/{BUNDLED}/*\n\
         Copyright: Ladybird authors and third-party contributors\n\
         License: BSD-2-Clause and others\n\
         Comment: See LICENSES.txt inside the runtime directory for full license texts, and\n \
         README for LGPL source archive details.\n\
         \n\
         License: MIT\n"
    );
    for line in license
        .lines()
        .skip_while(|line| !line.starts_with("Permission"))
    {
        if line.is_empty() {
            text.push_str(" .\n");
        } else {
            let _ = writeln!(text, " {line}");
        }
    }
    Ok(text)
}
