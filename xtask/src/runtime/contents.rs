//! Runtime manifest scanning, integrity verification, archive unpacking, and `.sha256` file
//! helpers using system `sha256sum`/`shasum` and `tar`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::{self, Write as _};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use tgk_ladybird::runtime::{
    ARCHIVE_EXTENSION, FileKind, MANIFEST, Runtime, RuntimeFile, is_sha256,
};

use crate::{Error, files};

/// Batch size for `sha256sum`/`shasum` invocations to stay well below `ARG_MAX`.
const HASHED_AT_ONCE: usize = 256;

const NEITHER: &str = "is neither a regular file, symlink, nor directory";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tools {
    sha256: (PathBuf, &'static [&'static str]),
    tar: PathBuf,
}

impl Default for Tools {
    fn default() -> Self {
        Self {
            sha256: sha256_program(),
            tar: "tar".into(),
        }
    }
}

/// Picks `sha256sum` when available on `PATH`, falling back to `shasum -a 256` on older macOS.
fn sha256_program() -> (PathBuf, &'static [&'static str]) {
    let on_path = std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|directory| directory.join("sha256sum").is_file())
    });
    if on_path {
        ("sha256sum".into(), &[])
    } else {
        ("shasum".into(), &["-a", "256"])
    }
}

impl Tools {
    pub(crate) fn sha256(&self, file: &Path) -> Result<String, Error> {
        let mut command = self.sha256_command();
        command.arg(file);
        let output = run(&self.sha256.0, &mut command)?;
        let text = String::from_utf8_lossy(&output.stdout);
        // `sha256sum` prefixes escaped filenames with a leading backslash.
        let line = text.strip_prefix('\\').unwrap_or(&text);
        line.get(..64)
            .filter(|digest| is_sha256(digest))
            .map(str::to_owned)
            .ok_or_else(|| self.unexpected(&text))
    }

    fn sha256_all(&self, root: &Path, files: &[&Path]) -> Result<Vec<String>, Error> {
        let mut digests = Vec::with_capacity(files.len());
        for chunk in files.chunks(HASHED_AT_ONCE) {
            let mut command = self.sha256_command();
            command.args(chunk).current_dir(root);
            let output = run(&self.sha256.0, &mut command)?;
            let text = String::from_utf8_lossy(&output.stdout);
            let lines: Vec<&str> = text.lines().collect();
            if lines.len() != chunk.len() {
                return Err(self.unexpected(&text));
            }
            for (line, file) in lines.into_iter().zip(chunk) {
                // Format: `<64-hex-chars><space><space-or-*><path>`.
                let digest = line.get(..64).filter(|digest| is_sha256(digest));
                let name = line.get(66..);
                match (digest, name) {
                    (Some(digest), Some(name)) if Some(name) == file.to_str() => {
                        digests.push(digest.to_owned());
                    }
                    _ => return Err(self.unexpected(line)),
                }
            }
        }
        Ok(digests)
    }

    fn unpack(&self, archive: &Path, into: &Path) -> Result<(), Error> {
        let mut command = Command::new(&self.tar);
        command.arg("-xzf").arg(archive).arg("-C").arg(into);
        run(&self.tar, &mut command).map(drop)
    }

    fn sha256_command(&self) -> Command {
        let mut command = Command::new(&self.sha256.0);
        command.args(self.sha256.1).arg("--");
        command
    }

    fn unexpected(&self, output: &str) -> Error {
        Error::Runtime(format!(
            "unexpected output from {}: {:?}",
            self.sha256.0.display(),
            output.chars().take(200).collect::<String>()
        ))
    }
}

fn run(tool: &Path, command: &mut Command) -> Result<Output, Error> {
    let output = command.stdin(Stdio::null()).output().map_err(|source| {
        let mut problem = format!("could not run {}: {source}", tool.display());
        if source.kind() == io::ErrorKind::NotFound {
            problem.push_str(" (make sure it is on PATH)");
        }
        Error::Runtime(problem)
    })?;
    if output.status.success() {
        return Ok(output);
    }
    let mut problem = format!("{} failed ({})", tool.display(), output.status);
    let said = String::from_utf8_lossy(&output.stderr);
    let said = said.trim();
    if !said.is_empty() {
        let _ = write!(problem, ": {}", said.chars().take(2000).collect::<String>());
    }
    Err(Error::Runtime(problem))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Damage {
    path: PathBuf,
    problem: &'static str,
}

impl fmt::Display for Damage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.path.display(), self.problem)
    }
}

fn damaged(root: &Path, damage: &[Damage]) -> Error {
    let mut problem = format!(
        "Ladybird runtime in {} does not match its manifest: ",
        root.display()
    );
    let _ = match damage {
        [] => write!(problem, "no differences"),
        [only] => write!(problem, "{only}"),
        [first, rest @ ..] => write!(problem, "{first}, and {} more", rest.len()),
    };
    Error::Runtime(problem)
}

fn executable(metadata: &fs::Metadata) -> bool {
    metadata.permissions().mode() & 0o100 != 0
}

fn contents(root: &Path) -> Result<BTreeMap<PathBuf, fs::Metadata>, Error> {
    Ok(files::walk(root)?
        .into_iter()
        .filter(|(_, metadata)| !metadata.is_dir())
        .filter_map(|(path, metadata)| Some((path.strip_prefix(root).ok()?.to_owned(), metadata)))
        .filter(|(path, _)| path != Path::new(MANIFEST))
        .collect())
}

/// Scans all files and symlinks under `root` (excluding `manifest.json`) and computes their
/// SHA-256 digests.
pub(crate) fn scan(root: &Path, tools: &Tools) -> Result<Vec<RuntimeFile>, Error> {
    let contents = contents(root)?;
    let mut files = Vec::with_capacity(contents.len());
    for (path, metadata) in &contents {
        let kind = if metadata.is_file() {
            FileKind::Regular {
                size: metadata.len(),
                sha256: String::new(),
                executable: executable(metadata),
            }
        } else if metadata.is_symlink() {
            let link = root.join(path);
            FileKind::Link {
                target: fs::read_link(&link).map_err(files::io("read", &link))?,
            }
        } else {
            return Err(damaged(
                root,
                &[Damage {
                    path: path.clone(),
                    problem: NEITHER,
                }],
            ));
        };
        files.push(RuntimeFile {
            path: path.clone(),
            kind,
        });
    }
    let regular: Vec<&Path> = contents
        .iter()
        .filter(|(_, metadata)| metadata.is_file())
        .map(|(path, _)| path.as_path())
        .collect();
    let digests = tools.sha256_all(root, &regular)?;
    let sha256s = files.iter_mut().filter_map(|file| match &mut file.kind {
        FileKind::Regular { sha256, .. } => Some(sha256),
        FileKind::Link { .. } => None,
    });
    for (sha256, digest) in sha256s.zip(digests) {
        *sha256 = digest;
    }
    Ok(files)
}

/// Compares the files on disk in `runtime` against its manifest and returns any discrepancies.
pub(crate) fn damage(runtime: &Runtime, tools: &Tools) -> Result<Vec<Damage>, Error> {
    let mut found = contents(&runtime.directory)?;
    let mut damage = Vec::new();
    let mut hashed: Vec<(&Path, &str)> = Vec::new();
    for file in &runtime.manifest.files {
        let problem = match (found.remove(&file.path), &file.kind) {
            (None, _) => Some("is missing"),
            (
                Some(metadata),
                FileKind::Regular {
                    size,
                    sha256,
                    executable: listed,
                },
            ) => {
                if !metadata.is_file() {
                    Some("is not a regular file")
                } else if metadata.len() != *size {
                    Some("has an unexpected size")
                } else if executable(&metadata) != *listed {
                    Some(if *listed {
                        "is missing the executable bit"
                    } else {
                        "is unexpectedly executable"
                    })
                } else {
                    hashed.push((&file.path, sha256));
                    None
                }
            }
            (Some(metadata), FileKind::Link { target }) => {
                if !metadata.is_symlink() {
                    Some("is not a symlink")
                } else if fs::read_link(runtime.directory.join(&file.path))
                    .ok()
                    .as_ref()
                    != Some(target)
                {
                    Some("points to an unexpected symlink target")
                } else {
                    None
                }
            }
        };
        if let Some(problem) = problem {
            damage.push(Damage {
                path: file.path.clone(),
                problem,
            });
        }
    }
    for (path, metadata) in found {
        let problem = if metadata.is_file() || metadata.is_symlink() {
            "is not listed in the manifest"
        } else {
            NEITHER
        };
        damage.push(Damage { path, problem });
    }
    let paths: Vec<&Path> = hashed.iter().map(|(path, _)| *path).collect();
    let digests = tools.sha256_all(&runtime.directory, &paths)?;
    for ((path, expected), digest) in hashed.into_iter().zip(digests) {
        if digest != expected {
            damage.push(Damage {
                path: path.to_owned(),
                problem: "has a mismatched SHA-256 digest",
            });
        }
    }
    damage.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(damage)
}

/// Unpacks a runtime `.tar.gz` into an empty directory `into` and verifies archive naming,
/// top-level layout, and every file against its manifest.
pub(crate) fn unpack(archive: &Path, into: &Path, tools: &Tools) -> Result<Runtime, Error> {
    tools.unpack(archive, into)?;
    let layout = |problem: String| {
        Error::Runtime(format!(
            "{} is not a valid Ladybird runtime archive: {problem}",
            archive.display()
        ))
    };
    let entries = files::read_dir(into)?;
    let root = match entries.as_slice() {
        [root]
            if root
                .symlink_metadata()
                .is_ok_and(|metadata| metadata.is_dir()) =>
        {
            root
        }
        _ => {
            return Err(layout(format!(
                "expected 1 top-level directory, found {} entries",
                entries.len()
            )));
        }
    };
    let runtime = Runtime::read(root).map_err(|error| Error::Runtime(error.to_string()))?;
    let stem = runtime.manifest.archive_stem();
    let name = |path: &Path| path.file_name().unwrap_or_default().to_owned();
    if name(root) != OsString::from(&stem) {
        return Err(layout(format!(
            "top-level directory is {}, expected {stem}",
            name(root).display()
        )));
    }
    if name(archive) != OsString::from(format!("{stem}{ARCHIVE_EXTENSION}")) {
        return Err(layout(format!(
            "archive filename is {}, expected {stem}{ARCHIVE_EXTENSION}",
            name(archive).display()
        )));
    }
    let damage = damage(&runtime, tools)?;
    if damage.is_empty() {
        Ok(runtime)
    } else {
        Err(damaged(&runtime.directory, &damage))
    }
}

pub(crate) fn digest_path(file: &Path) -> PathBuf {
    let mut path = OsString::from(file);
    path.push(".sha256");
    PathBuf::from(path)
}

pub(crate) fn digest_line(sha256: &str, name: &str) -> String {
    format!("{sha256}  {name}\n")
}

pub(crate) fn read_digest_file(path: &Path) -> Result<Option<String>, Error> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text
            .get(..64)
            .filter(|digest| is_sha256(digest))
            .map(str::to_owned)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(files::io("read", path)(source)),
    }
}
