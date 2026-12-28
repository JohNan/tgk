//! Linux runtime layout (`libexec/`, `lib/`, `share/Lagom/`) and ELF inspection helpers.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::Path;

use super::{Conventions, Load, LoadCommands};
use crate::files::{self, text};
use crate::step::Step;
use crate::{Error, workspace_root};

pub(super) const CONVENTIONS: Conventions = Conventions {
    executables: "libexec",
    libraries: "lib",
    host: "libexec/tgk-ladybird-host",
    strip: &[],
    system: &["/usr/lib/", "/lib/", "/usr/lib64/", "/lib64/"],
    tar_create: &[
        "--no-recursion",
        "--format=gnu",
        "--owner=0",
        "--group=0",
        "--numeric-owner",
        "--no-xattrs",
        "--no-acls",
        "--no-selinux",
        "-c",
    ],
};

/// Subtrees copied from Ladybird's install prefix (leaves behind the browser UI in `bin/`, Qt
/// plugins, and desktop integration files).
const KEPT: [&str; 3] = ["libexec", "lib", "share/Lagom"];

pub(super) fn assemble(installed: &Path, root: &Path) -> Result<(), Error> {
    for part in KEPT {
        let target = root.join(part);
        if let Some(parent) = target.parent() {
            files::create_dir(parent)?;
        }
        files::rename(&installed.join(part), &target)?;
    }
    Ok(())
}

/// Restores ICU's data library from vcpkg, because Ladybird's install strips it and GNU `strip`
/// corrupts it after vcpkg's `patchelf` edit.
pub(super) fn restore_icu_data(root: &Path, vcpkg: &Path) -> Result<(), Error> {
    let library = files::canonical(&vcpkg.join("lib/libicudata.so"))?;
    let name = library.file_name().unwrap_or_default();
    files::copy(&library, &root.join(CONVENTIONS.libraries).join(name))
}

/// Finds shared libraries in `lib/` that no installed ELF binary references via `DT_NEEDED`
/// (e.g., FFmpeg libraries loaded at runtime via `dlopen`) so pruning keeps them.
pub(super) fn loaded_by_name(installed: &Path) -> Result<Vec<String>, Error> {
    let lib = installed.join(CONVENTIONS.libraries);
    let mut loaded = BTreeSet::new();
    for (path, metadata) in files::walk(installed)? {
        if !metadata.is_file() || !is_elf(&path) {
            continue;
        }
        let itself = files::canonical(&path)?;
        for name in load_commands(&path)?.libraries {
            if let Ok(file) = lib.join(&name).canonicalize()
                && file != itself
            {
                loaded.insert(file);
            }
        }
    }
    let mut by_name = Vec::new();
    for path in files::read_dir(&lib)? {
        let metadata = path.symlink_metadata().map_err(files::io("read", &path))?;
        if metadata.is_file() && is_elf(&path) && !loaded.contains(&files::canonical(&path)?) {
            by_name.push(
                path.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    Ok(by_name)
}

pub(super) fn classify(name: &str, libraries: &Path) -> Load {
    if name.is_empty() || name.contains('/') {
        Load::Elsewhere(name.to_owned())
    } else if libraries.join(name).symlink_metadata().is_ok() {
        Load::Runtime(name.to_owned())
    } else {
        Load::System
    }
}

pub(super) fn relative(path: &str) -> bool {
    path.split(':')
        .all(|directory| directory.starts_with("$ORIGIN") || directory.starts_with("${ORIGIN}"))
}

pub(super) fn load_commands(binary: &Path) -> Result<LoadCommands, Error> {
    let listing = Step::program(
        format!("inspecting ELF dynamic section of {}", binary.display()),
        "readelf",
        ["--dynamic", "--wide", text(binary)?],
    )
    .output(workspace_root())?;
    Ok(parse(&listing))
}

fn parse(listing: &str) -> LoadCommands {
    let mut commands = LoadCommands::default();
    let mut own = None;
    for line in listing.lines() {
        // Format: ` 0x0000000000000001 (NEEDED)  Shared library: [libc.so.6]`
        let Some((tag, rest)) = line
            .trim()
            .split_once(") ")
            .and_then(|(start, rest)| Some((start.split_once(" (")?.1, rest)))
        else {
            continue;
        };
        let Some(value) = rest
            .split_once('[')
            .and_then(|(_, value)| value.strip_suffix(']'))
        else {
            continue;
        };
        match tag {
            "NEEDED" => commands.libraries.push(value.to_owned()),
            "SONAME" => own = Some(value.to_owned()),
            "RUNPATH" | "RPATH" => commands.rpaths.push(value.to_owned()),
            _ => {}
        }
    }
    if let Some(own) = own {
        commands.libraries.insert(0, own);
    }
    commands
}

pub(super) fn unknown_to_the_system<'a>(
    libraries: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<&'a str>, Error> {
    let cache = Step::program("reading ldconfig cache", "ldconfig", ["--print-cache"])
        .output(workspace_root())?;
    let known: BTreeSet<&str> = cache
        .lines()
        .filter_map(|line| line.trim().split_once(' ').map(|(name, _)| name))
        .collect();
    Ok(libraries
        .into_iter()
        .filter(|name| !known.contains(name))
        .collect())
}

pub(super) fn is_elf(file: &Path) -> bool {
    let mut magic = [0; 4];
    File::open(file)
        .and_then(|mut file| file.read_exact(&mut magic))
        .is_ok_and(|()| magic == *b"\x7fELF")
}

/// Scans `/proc/*/maps` for files mapped by processes whose executable lives under `runtime`.
pub(super) fn mapped_files(runtime: &Path) -> Vec<String> {
    let Ok(processes) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut mapped = Vec::new();
    for process in processes.flatten() {
        let directory = process.path();
        let ours = fs::read_link(directory.join("exe"))
            .is_ok_and(|executable| executable.starts_with(runtime));
        let Some(maps) = ours
            .then(|| fs::read_to_string(directory.join("maps")).ok())
            .flatten()
        else {
            continue;
        };
        // Format: `address perms offset device inode path` (optional ` (deleted)` suffix).
        mapped.extend(maps.lines().filter_map(|line| {
            let path = line.splitn(6, ' ').nth(5)?.trim_start();
            let path = path.strip_suffix(" (deleted)").unwrap_or(path);
            path.starts_with('/').then(|| path.to_owned())
        }));
    }
    mapped
}
