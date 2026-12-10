//! File-system helpers that wrap I/O errors with the operation and path.

use std::fs;
use std::path::{Path, PathBuf};

use crate::{Error, workspace_root};

pub(crate) fn io(action: &str, path: &Path) -> impl FnOnce(std::io::Error) -> Error + use<> {
    let action = format!("{action} {}", path.display());
    move |source| Error::Io { action, source }
}

pub(crate) fn read(path: &Path) -> Result<String, Error> {
    fs::read_to_string(path).map_err(io("read", path))
}

pub(crate) fn write(path: &Path, contents: impl AsRef<[u8]>) -> Result<(), Error> {
    fs::write(path, contents).map_err(io("write", path))
}

pub(crate) fn create_dir(path: &Path) -> Result<(), Error> {
    fs::create_dir_all(path).map_err(io("create", path))
}

/// Removes any existing entry at `path` and recreates it as an empty directory.
pub(crate) fn fresh(path: &Path) -> Result<(), Error> {
    if path.symlink_metadata().is_ok() {
        remove(path)?;
    }
    create_dir(path)
}

pub(crate) fn copy(from: &Path, to: &Path) -> Result<(), Error> {
    fs::copy(from, to)
        .map(drop)
        .map_err(io(&format!("copy {} to", from.display()), to))
}

pub(crate) fn link(target: &Path, at: &Path) -> Result<(), Error> {
    std::os::unix::fs::symlink(target, at).map_err(io("create symlink", at))
}

pub(crate) fn rename(from: &Path, to: &Path) -> Result<(), Error> {
    fs::rename(from, to).map_err(io(&format!("move {} to", from.display()), to))
}

pub(crate) fn remove(path: &Path) -> Result<(), Error> {
    let directory = path
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir());
    if directory {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
    .map_err(io("remove", path))
}

/// Sorted entries of `path`.
pub(crate) fn read_dir(path: &Path) -> Result<Vec<PathBuf>, Error> {
    let mut paths = fs::read_dir(path)
        .map_err(io("read", path))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(io("read", path))?;
    paths.sort();
    Ok(paths)
}

/// Recursively walks `path` in sorted pre-order without following symlinks.
pub(crate) fn walk(path: &Path) -> Result<Vec<(PathBuf, fs::Metadata)>, Error> {
    let mut found = Vec::new();
    for entry in read_dir(path)? {
        let metadata = entry.symlink_metadata().map_err(io("read", &entry))?;
        let directory = metadata.is_dir();
        found.push((entry.clone(), metadata));
        if directory {
            found.extend(walk(&entry)?);
        }
    }
    Ok(found)
}

pub(crate) fn canonical(path: &Path) -> Result<PathBuf, Error> {
    path.canonicalize().map_err(io("resolve", path))
}

pub(crate) fn root() -> Result<PathBuf, Error> {
    canonical(workspace_root())
}

/// Converts `path` to UTF-8 for passing to external commands.
pub(crate) fn text(path: &Path) -> Result<&str, Error> {
    path.to_str().ok_or_else(|| Error::Io {
        action: format!("pass {} as a command argument", path.display()),
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, "path is not valid UTF-8"),
    })
}
