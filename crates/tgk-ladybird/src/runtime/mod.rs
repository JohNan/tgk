//! Ladybird runtime layout and manifest parsing.
//!
//! A `tgk` Ladybird runtime is a relocatable directory containing `tgk-ladybird-host`, Ladybird's
//! helper processes, shared libraries, and resources. Release packages of `tg` place it under
//! [`BUNDLED`] beside `bin/tg`; [`locate`](crate::locate) finds it both next to the running
//! executable and through an installed `tg` on `PATH`.
//!
//! Each runtime has a `manifest.json` at its root describing its Ladybird revision, protocol
//! version, target platform, and every file in the bundle (with sizes and SHA-256 digests) so
//! packages can be verified file by file.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use tgk_core::json::Json;

use crate::manifest::{self, ManifestError};
use crate::protocol::Version;

/// Filename of the runtime manifest at the root of a runtime directory.
pub const MANIFEST: &str = "manifest.json";

/// Manifest schema format version supported by this build of `tgk`.
const FORMAT: u64 = 1;

/// Filename prefix for runtime release archives.
pub const ARCHIVE_PREFIX: &str = "tgk-ladybird-runtime-";

/// File extension for runtime release archives.
pub const ARCHIVE_EXTENSION: &str = ".tar.gz";

/// Architecture name used in runtime identifiers (`arm64` on 64-bit ARM to match Apple/release
/// naming).
#[cfg(target_arch = "aarch64")]
const ARCH: &str = "arm64";
#[cfg(not(target_arch = "aarch64"))]
const ARCH: &str = std::env::consts::ARCH;

/// Returns the current platform identifier used in runtime names (for example, `macos-arm64` or
/// `linux-x86_64`).
#[must_use]
pub fn platform() -> String {
    format!("{}-{ARCH}", std::env::consts::OS)
}

/// Path to the bundled runtime directory relative to a package prefix (beside `bin/`).
pub const BUNDLED: &str = "libexec/tgk/runtime";

/// Resolves the bundled runtime directory next to the running executable (following symlinks such
/// as Homebrew's `bin/tg`), or returns `None` if no bundled runtime exists.
#[must_use]
pub(crate) fn bundled_directory() -> Option<PathBuf> {
    bundled_beside(&std::env::current_exe().ok()?)
}

/// Resolves the runtime directory of the first `tg` on `PATH` that has one (following symlinks),
/// or returns `None` if none is found.
#[must_use]
pub(crate) fn installed_directory() -> Option<PathBuf> {
    installed_on(&std::env::var_os("PATH")?)
}

fn installed_on(path: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path).find_map(|directory| bundled_beside(&directory.join("tg")))
}

fn bundled_beside(executable: &Path) -> Option<PathBuf> {
    let executable = executable.canonicalize().ok()?;
    let directory = executable.parent()?.parent()?.join(BUNDLED);
    directory.is_dir().then_some(directory)
}

/// Returns the first 12 characters of a Git revision hash.
#[must_use]
pub fn short_revision(revision: &str) -> &str {
    revision.get(..12).unwrap_or(revision)
}

/// Builds a runtime version string from a Ladybird revision and protocol version (for example,
/// `d0b4507d5fee-p1.3`).
#[must_use]
pub fn version(ladybird_revision: &str, protocol: &Version) -> String {
    format!("{}-p{protocol}", short_revision(ladybird_revision))
}

/// Returns the archive filename stem and top-level directory name for a runtime (for example,
/// `tgk-ladybird-runtime-d0b4507d5fee-p1.3-macos-arm64`).
#[must_use]
pub fn archive_stem(version: &str, platform: &str) -> String {
    format!("{ARCHIVE_PREFIX}{version}-{platform}")
}

/// Metadata and file inventory parsed from a runtime's `manifest.json`.
#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeManifest {
    /// Runtime version string (see [`version`]). Must be a safe single filename component.
    pub version: String,
    /// Target platform identifier (see [`platform`]).
    pub platform: String,
    /// Wire protocol version supported by the bundled host.
    pub protocol: Version,
    /// `tgk` version the host was built from.
    pub host_version: String,
    /// Full Ladybird Git revision the runtime was built from.
    pub ladybird_revision: String,
    /// Commit timestamp of `ladybird_revision` in UTC (for example, `2026-12-04T06:36:22Z`).
    pub ladybird_date: String,
    /// Path to `tgk-ladybird-host`, relative to the runtime root.
    pub host: PathBuf,
    /// Every file in the runtime except `manifest.json`, with forward-slash relative paths.
    pub files: Vec<RuntimeFile>,
}

/// A single file or symlink entry in a [`RuntimeManifest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeFile {
    /// Path relative to the runtime root.
    pub path: PathBuf,
    /// File metadata or symlink target.
    pub kind: FileKind,
}

/// File entry type in a [`RuntimeManifest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileKind {
    /// A regular file with its expected size and SHA-256 checksum.
    Regular {
        /// File length in bytes.
        size: u64,
        /// Lowercase 64-character hex SHA-256 digest.
        sha256: String,
        /// Whether the file should have execute permission set.
        executable: bool,
    },
    /// A relative symlink pointing to another regular file inside the runtime (such as versioned
    /// shared library aliases).
    Link {
        /// Symlink target relative to the link's parent directory.
        target: PathBuf,
    },
}

impl RuntimeManifest {
    /// Reads and validates a runtime manifest from `path`.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read, is not valid JSON, uses an unsupported format,
    /// or fails manifest validation.
    pub fn read(path: &Path) -> Result<Self, ManifestError> {
        Self::parse(&manifest::read_text(path)?, path)
    }

    /// Parses and validates a runtime manifest from `text`, using `path` for error messages.
    ///
    /// # Errors
    ///
    /// Returns an error if `text` is invalid JSON, uses an unsupported format version, or fails
    /// manifest validation.
    pub fn parse(text: &str, path: &Path) -> Result<Self, ManifestError> {
        let json = manifest::parse_json(text, path)?;
        let invalid = |name| ManifestError::member(path, name);
        match json.get("format").and_then(Json::as_u64) {
            Some(FORMAT) => {}
            Some(found) => {
                return Err(ManifestError::Format {
                    path: path.to_owned(),
                    found,
                });
            }
            None => return Err(invalid("format")),
        }
        let text = |name| manifest::text_member(&json, name, path);
        let protocol = manifest::protocol(&json, path)?;
        let host = json
            .get("host")
            .and_then(Json::as_str)
            .and_then(relative_path)
            .ok_or_else(|| invalid("host"))?;
        let entries = json
            .get("files")
            .and_then(Json::as_array)
            .ok_or_else(|| invalid("files"))?;
        let mut files = Vec::with_capacity(entries.len());
        for (index, entry) in entries.iter().enumerate() {
            let file = RuntimeFile::parse(entry).map_err(|problem| ManifestError::File {
                path: path.to_owned(),
                index,
                problem,
            })?;
            files.push(file);
        }
        let version = text("version")?;
        if !plain_name(&version) {
            return Err(invalid("version"));
        }
        let manifest = Self {
            version,
            platform: text("platform")?,
            protocol,
            host_version: text("host_version")?,
            ladybird_revision: text("ladybird_revision")?,
            ladybird_date: text("ladybird_date")?,
            host,
            files,
        };
        manifest.check(path)?;
        Ok(manifest)
    }

    /// Validates cross-entry invariants: unique paths, symlinks staying within the runtime and
    /// pointing to listed regular files, and `host` pointing to a listed executable.
    fn check(&self, path: &Path) -> Result<(), ManifestError> {
        let entry = |index, problem| ManifestError::File {
            path: path.to_owned(),
            index,
            problem,
        };
        let mut kinds = HashMap::with_capacity(self.files.len());
        for (index, file) in self.files.iter().enumerate() {
            if kinds.insert(file.path.as_path(), &file.kind).is_some() {
                return Err(entry(index, "duplicate path"));
            }
        }
        for (index, file) in self.files.iter().enumerate() {
            if let FileKind::Link { target } = &file.kind {
                let resolved = resolve_link(&file.path, target)
                    .ok_or_else(|| entry(index, "symlink target escapes the runtime directory"))?;
                if !matches!(
                    kinds.get(resolved.as_path()),
                    Some(FileKind::Regular { .. })
                ) {
                    return Err(entry(index, "symlink target is not a listed regular file"));
                }
            }
        }
        match kinds.get(self.host.as_path()) {
            Some(FileKind::Regular {
                executable: true, ..
            }) => Ok(()),
            _ => Err(ManifestError::member(path, "host")),
        }
    }

    /// Serializes the manifest to pretty-printed JSON, or returns `None` if any path is not valid
    /// UTF-8.
    #[must_use]
    pub fn to_json(&self) -> Option<String> {
        let files = self
            .files
            .iter()
            .map(RuntimeFile::to_json)
            .collect::<Option<Vec<_>>>()?;
        let json = Json::object([
            ("format", Json::from(FORMAT)),
            ("version", Json::from(self.version.as_str())),
            ("platform", Json::from(self.platform.as_str())),
            ("protocol", manifest::protocol_json(&self.protocol)),
            ("host_version", Json::from(self.host_version.as_str())),
            (
                "ladybird_revision",
                Json::from(self.ladybird_revision.as_str()),
            ),
            ("ladybird_date", Json::from(self.ladybird_date.as_str())),
            ("host", Json::from(self.host.to_str()?)),
            ("files", Json::Array(files)),
        ]);
        Some(json.pretty() + "\n")
    }

    /// Returns the archive filename stem for this runtime (see [`archive_stem`]).
    #[must_use]
    pub fn archive_stem(&self) -> String {
        archive_stem(&self.version, &self.platform)
    }

    /// Total size in bytes of all regular files in the runtime (excluding symlinks).
    #[must_use]
    pub fn size(&self) -> u64 {
        self.files
            .iter()
            .map(|file| match file.kind {
                FileKind::Regular { size, .. } => size,
                FileKind::Link { .. } => 0,
            })
            .sum()
    }
}

impl RuntimeFile {
    fn parse(json: &Json) -> Result<Self, &'static str> {
        let path = json
            .get("path")
            .and_then(Json::as_str)
            .and_then(relative_path)
            .ok_or("path is missing or not a relative path inside the runtime")?;
        if path == Path::new(MANIFEST) {
            return Err("manifest cannot list itself");
        }
        let kind = if let Some(target) = json.get("link") {
            let target = target
                .as_str()
                .filter(|target| !target.is_empty() && !target.starts_with('/'))
                .ok_or("symlink target is missing or not a relative path")?;
            FileKind::Link {
                target: PathBuf::from(target),
            }
        } else {
            let size = json
                .get("size")
                .and_then(Json::as_u64)
                .ok_or("missing size")?;
            let sha256 = json
                .get("sha256")
                .and_then(Json::as_str)
                .filter(|digest| is_sha256(digest))
                .ok_or("SHA-256 digest is missing or not 64 lowercase hex digits")?
                .to_owned();
            let executable = match json.get("executable") {
                None => false,
                Some(value) => value.as_bool().ok_or("`executable` must be a boolean")?,
            };
            FileKind::Regular {
                size,
                sha256,
                executable,
            }
        };
        Ok(Self { path, kind })
    }

    fn to_json(&self) -> Option<Json> {
        let path = ("path", Json::from(self.path.to_str()?));
        Some(match &self.kind {
            FileKind::Regular {
                size,
                sha256,
                executable,
            } => {
                let mut members = vec![
                    path,
                    ("size", Json::from(*size)),
                    ("sha256", Json::from(sha256.as_str())),
                ];
                if *executable {
                    members.push(("executable", Json::from(true)));
                }
                Json::object(members)
            }
            FileKind::Link { target } => {
                Json::object([path, ("link", Json::from(target.to_str()?))])
            }
        })
    }
}

/// Returns `true` if `text` is a valid 64-character lowercase hexadecimal SHA-256 digest.
#[must_use]
pub fn is_sha256(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Returns `true` if `text` is safe as a single filename component (no leading dot or path
/// separators).
fn plain_name(text: &str) -> bool {
    !text.is_empty()
        && !text.starts_with('.')
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

/// Validates a normalized relative path inside the runtime (forward slashes, no `.`/`..`,
/// backslashes, or control characters).
fn relative_path(text: &str) -> Option<PathBuf> {
    let inside = !text.is_empty()
        && !text.contains(|c: char| c == '\\' || c.is_control())
        && text
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..");
    inside.then(|| PathBuf::from(text))
}

/// Resolves symlink `target` relative to `link`, returning `None` if it escapes the runtime root.
fn resolve_link(link: &Path, target: &Path) -> Option<PathBuf> {
    let mut resolved: Vec<&str> = link
        .parent()?
        .to_str()?
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    for part in target.to_str()?.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                resolved.pop()?;
            }
            name => resolved.push(name),
        }
    }
    Some(PathBuf::from(resolved.join("/")))
}

/// A Ladybird runtime directory and its parsed [`RuntimeManifest`].
#[derive(Debug, Clone, PartialEq)]
pub struct Runtime {
    /// Root directory of the runtime.
    pub directory: PathBuf,
    /// Parsed `manifest.json`.
    pub manifest: RuntimeManifest,
}

impl Runtime {
    /// Opens a runtime directory and parses its `manifest.json`.
    ///
    /// # Errors
    ///
    /// Returns an error if `manifest.json` cannot be read or is invalid.
    pub fn read(directory: &Path) -> Result<Self, ManifestError> {
        let manifest = RuntimeManifest::read(&directory.join(MANIFEST))?;
        Ok(Self {
            directory: directory.to_owned(),
            manifest,
        })
    }

    /// Full path to the runtime's `tgk-ladybird-host` executable.
    #[must_use]
    pub fn host(&self) -> PathBuf {
        self.directory.join(&self.manifest.host)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;

    use super::*;
    use crate::protocol::VERSION;

    pub(crate) fn manifest() -> RuntimeManifest {
        RuntimeManifest {
            version: version("d0b4507d5fee022fe043912fe22a562ab470c4b8", &VERSION),
            platform: platform(),
            protocol: VERSION,
            host_version: "0.0.0".to_owned(),
            ladybird_revision: "d0b4507d5fee022fe043912fe22a562ab470c4b8".to_owned(),
            ladybird_date: "2026-12-04T06:36:22Z".to_owned(),
            host: "Ladybird.app/Contents/MacOS/tgk-ladybird-host".into(),
            files: vec![
                RuntimeFile {
                    path: "Ladybird.app/Contents/MacOS/tgk-ladybird-host".into(),
                    kind: FileKind::Regular {
                        size: 3,
                        sha256: "a".repeat(64),
                        executable: true,
                    },
                },
                RuntimeFile {
                    path: "Ladybird.app/Contents/lib/liblagom-ak.0.1.0.dylib".into(),
                    kind: FileKind::Regular {
                        size: 5,
                        sha256: "b".repeat(64),
                        executable: false,
                    },
                },
                RuntimeFile {
                    path: "Ladybird.app/Contents/lib/liblagom-ak.0.dylib".into(),
                    kind: FileKind::Link {
                        target: "liblagom-ak.0.1.0.dylib".into(),
                    },
                },
            ],
        }
    }

    fn parse(text: &str) -> Result<RuntimeManifest, String> {
        RuntimeManifest::parse(text, Path::new("m.json")).map_err(|error| error.to_string())
    }

    #[test]
    fn names_follow_the_revision_protocol_and_platform() {
        let protocol = Version { major: 1, minor: 3 };
        let version = version("d0b4507d5fee022fe043912fe22a562ab470c4b8", &protocol);
        assert_eq!(version, "d0b4507d5fee-p1.3");
        assert_eq!(
            archive_stem(&version, "macos-arm64"),
            "tgk-ladybird-runtime-d0b4507d5fee-p1.3-macos-arm64"
        );
        assert_eq!(super::version("abc", &protocol), "abc-p1.3");
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            assert_eq!(platform(), "macos-arm64");
        }
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            assert_eq!(platform(), "linux-x86_64");
        }
    }

    #[test]
    fn archives_are_named_after_the_runtime_and_its_platform() {
        assert_eq!(
            format!(
                "{}{ARCHIVE_EXTENSION}",
                archive_stem("d0b4507d5fee-p1.3", "macos-arm64")
            ),
            "tgk-ladybird-runtime-d0b4507d5fee-p1.3-macos-arm64.tar.gz"
        );
        assert_eq!(short_revision("d0b4507d5fee022fe043"), "d0b4507d5fee");
        assert_eq!(short_revision("abc"), "abc");
    }

    #[test]
    fn manifests_read_back() {
        let manifest = manifest();
        let text = manifest.to_json().unwrap();
        assert!(text.contains("\"format\": 1"), "{text}");
        assert!(
            text.contains("\"link\": \"liblagom-ak.0.1.0.dylib\""),
            "{text}"
        );
        assert_eq!(parse(&text), Ok(manifest.clone()));
        assert_eq!(manifest.size(), 8);
        assert_eq!(
            manifest.archive_stem(),
            format!(
                "tgk-ladybird-runtime-d0b4507d5fee-p{VERSION}-{}",
                platform()
            )
        );
    }

    #[test]
    fn invalid_manifests_say_what_is_wrong() {
        let text = manifest().to_json().unwrap();
        let replaced = |from: &str, to: &str| {
            assert!(text.contains(from), "{from}");
            parse(&text.replacen(from, to, 1)).unwrap_err()
        };
        assert_eq!(
            replaced("\"format\": 1", "\"format\": 2"),
            "unsupported manifest format 2 in m.json"
        );
        assert_eq!(
            replaced("\"format\": 1,", ""),
            "invalid manifest m.json: `format` is missing or invalid"
        );
        assert_eq!(
            replaced(
                "\"host\": \"Ladybird.app/Contents/MacOS/tgk-ladybird-host\"",
                "\"host\": \"/usr/bin/true\""
            ),
            "invalid manifest m.json: `host` is missing or invalid"
        );
        assert_eq!(
            replaced(
                "\"path\": \"Ladybird.app/Contents/lib/liblagom-ak.0.1.0.dylib\"",
                "\"path\": \"Ladybird.app/../../etc/passwd\""
            ),
            "invalid manifest m.json: `files[1]`: path is missing or not a relative path inside \
             the runtime"
        );
        assert_eq!(
            replaced(&"b".repeat(64), &"B".repeat(64)),
            "invalid manifest m.json: `files[1]`: SHA-256 digest is missing or not 64 lowercase \
             hex digits"
        );
        assert_eq!(
            replaced(
                "\"link\": \"liblagom-ak.0.1.0.dylib\"",
                "\"link\": \"../../../../outside\""
            ),
            "invalid manifest m.json: `files[2]`: symlink target escapes the runtime directory"
        );
        assert_eq!(
            replaced(
                "\"link\": \"liblagom-ak.0.1.0.dylib\"",
                "\"link\": \"liblagom-ak.0.dylib\""
            ),
            "invalid manifest m.json: `files[2]`: symlink target is not a listed regular file"
        );
        assert_eq!(
            replaced(
                "\"Ladybird.app/Contents/lib/liblagom-ak.0.dylib\"",
                "\"Ladybird.app/Contents/lib/liblagom-ak.0.1.0.dylib\""
            ),
            "invalid manifest m.json: `files[2]`: duplicate path"
        );
        assert_eq!(
            replaced("\"executable\": true", "\"executable\": false"),
            "invalid manifest m.json: `host` is missing or invalid"
        );
        let version = format!("\"version\": \"{}\"", manifest().version);
        for name in ["", ".x", ".", "..", "a/b", "../x", "a b", "a\\\\b"] {
            assert_eq!(
                replaced(&version, &format!("\"version\": \"{name}\"")),
                "invalid manifest m.json: `version` is missing or invalid",
                "{name:?}"
            );
        }
        assert_eq!(
            replaced(
                "\"Ladybird.app/Contents/lib/liblagom-ak.0.dylib\"",
                "\"manifest.json\""
            ),
            "invalid manifest m.json: `files[2]`: manifest cannot list itself"
        );
    }

    #[test]
    fn paths_stay_inside_the_runtime() {
        assert_eq!(relative_path("a/b"), Some(PathBuf::from("a/b")));
        for outside in [
            "", "/a", "a//b", "a/", "./a", "a/../b", "..", "a/.", "a\\b", "a\nb",
        ] {
            assert_eq!(relative_path(outside), None, "{outside:?}");
        }
        let resolve = |link: &str, target: &str| resolve_link(Path::new(link), Path::new(target));
        assert_eq!(resolve("lib/a", "b"), Some(PathBuf::from("lib/b")));
        assert_eq!(resolve("lib/a", "../x/b"), Some(PathBuf::from("x/b")));
        assert_eq!(resolve("lib/a", "./b"), Some(PathBuf::from("lib/b")));
        assert_eq!(resolve("lib/a", "../../b"), None);
        assert_eq!(resolve("a", "../b"), None);
        assert!(is_sha256(&"0123456789abcdef".repeat(4)));
        assert!(!is_sha256(&"0".repeat(63)));
        assert!(!is_sha256(&"g".repeat(64)));
    }

    pub(crate) fn scratch(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("tgk-ladybird-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    pub(crate) fn put(root: &Path, manifest: &RuntimeManifest) -> Runtime {
        fs::create_dir_all(root.join(manifest.host.parent().unwrap())).unwrap();
        fs::write(root.join(&manifest.host), b"").unwrap();
        fs::write(root.join(MANIFEST), manifest.to_json().unwrap()).unwrap();
        Runtime::read(root).unwrap()
    }

    #[test]
    fn a_package_keeps_its_runtime_beside_its_executable() {
        let directory = scratch("bundled");
        let package = directory.join("package");
        let executable = package.join("bin/tg");
        fs::create_dir_all(executable.parent().unwrap()).unwrap();
        fs::write(&executable, b"").unwrap();
        assert_eq!(bundled_beside(&executable), None);
        fs::create_dir_all(package.join(BUNDLED)).unwrap();
        let bundled = Some(package.join(BUNDLED).canonicalize().unwrap());
        assert_eq!(bundled_beside(&executable), bundled);
        // Follow symlinks (such as Homebrew's `bin/tg`) into the package directory.
        let link = directory.join("bin/tg");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&executable, &link).unwrap();
        assert_eq!(bundled_beside(&link), bundled);
        // Skip an earlier `tg` on `PATH` that has no bundled runtime and keep searching.
        let other = directory.join("other");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("tg"), b"").unwrap();
        let path = std::env::join_paths([&other, link.parent().unwrap()]).unwrap();
        assert_eq!(installed_on(&path), bundled);
        assert_eq!(installed_on(other.as_os_str()), None);
        fs::remove_dir_all(&directory).unwrap();
    }
}
