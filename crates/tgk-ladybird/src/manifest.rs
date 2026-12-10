//! JSON helpers and error types for runtime manifests ([`ManifestError`]).

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use tgk_core::json::{Json, JsonError};

use crate::protocol::Version;

/// Errors returned when reading or validating a runtime `manifest.json`.
#[derive(Debug)]
#[non_exhaustive]
pub enum ManifestError {
    /// Reading the manifest file failed.
    Io {
        /// Path to the manifest file.
        path: PathBuf,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// The file does not contain valid JSON.
    Json {
        /// Path to the manifest file.
        path: PathBuf,
        /// JSON parse error.
        source: JsonError,
    },
    /// A required field is missing or has the wrong type.
    Member {
        /// Path to the manifest file.
        path: PathBuf,
        /// Name of the missing or invalid field.
        name: &'static str,
    },
    /// The manifest uses a format version this build of `tgk` does not support.
    Format {
        /// Path to the manifest file.
        path: PathBuf,
        /// Unsupported format version found in the file.
        found: u64,
    },
    /// An entry in the manifest's `files` array is invalid.
    File {
        /// Path to the manifest file.
        path: PathBuf,
        /// Zero-based index of the invalid entry in `files`.
        index: usize,
        /// Description of what is wrong with the entry.
        problem: &'static str,
    },
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "failed to read {}: {source}", path.display()),
            Self::Json { path, source } => {
                write!(f, "invalid manifest {}: {source}", path.display())
            }
            Self::Member { path, name } => write!(
                f,
                "invalid manifest {}: `{name}` is missing or invalid",
                path.display()
            ),
            Self::Format { path, found } => write!(
                f,
                "unsupported manifest format {found} in {}",
                path.display()
            ),
            Self::File {
                path,
                index,
                problem,
            } => write!(
                f,
                "invalid manifest {}: `files[{index}]`: {problem}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for ManifestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Json { source, .. } => Some(source),
            Self::Member { .. } | Self::Format { .. } | Self::File { .. } => None,
        }
    }
}

impl ManifestError {
    pub(crate) fn member(path: &Path, name: &'static str) -> Self {
        Self::Member {
            path: path.to_owned(),
            name,
        }
    }
}

pub(crate) fn read_text(path: &Path) -> Result<String, ManifestError> {
    std::fs::read_to_string(path).map_err(|source| ManifestError::Io {
        path: path.to_owned(),
        source,
    })
}

pub(crate) fn parse_json(text: &str, path: &Path) -> Result<Json, ManifestError> {
    Json::parse(text).map_err(|source| ManifestError::Json {
        path: path.to_owned(),
        source,
    })
}

pub(crate) fn text_member(
    json: &Json,
    name: &'static str,
    path: &Path,
) -> Result<String, ManifestError> {
    json.get(name)
        .and_then(Json::as_str)
        .map(str::to_owned)
        .ok_or_else(|| ManifestError::member(path, name))
}

pub(crate) fn protocol(json: &Json, path: &Path) -> Result<Version, ManifestError> {
    let number = |name| {
        json.get("protocol")
            .and_then(|protocol| protocol.get(name))
            .and_then(Json::as_u64)
            .and_then(|value| u16::try_from(value).ok())
            .ok_or_else(|| ManifestError::member(path, "protocol"))
    };
    Ok(Version {
        major: number("major")?,
        minor: number("minor")?,
    })
}

pub(crate) fn protocol_json(version: &Version) -> Json {
    Json::object([
        ("major", Json::from(version.major)),
        ("minor", Json::from(version.minor)),
    ])
}
