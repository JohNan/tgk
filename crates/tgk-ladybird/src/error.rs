//! Errors from finding, starting, or talking to the Ladybird host.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::process::ExitStatus;

use crate::manifest::ManifestError;
use crate::protocol::wire::DecodeError;
use crate::protocol::{TooLarge, VERSION, Version};

/// Errors returned when locating, launching, or communicating with `tgk-ladybird-host`.
#[derive(Debug)]
#[non_exhaustive]
pub enum LadybirdError {
    /// No host binary was configured and no Ladybird runtime was found (see
    /// [`locate`](crate::locate)).
    NotFound,
    /// The resolved host path does not exist.
    Missing {
        /// Path that was checked.
        path: PathBuf,
    },
    /// A runtime's `manifest.json` could not be read or parsed.
    Manifest(ManifestError),
    /// Spawning the host process failed.
    Spawn {
        /// Path to the host executable.
        path: PathBuf,
        /// Underlying OS error.
        source: io::Error,
    },
    /// The host's protocol version is incompatible with this version of `tgk`.
    Version {
        /// Path to the host executable.
        path: PathBuf,
        /// Protocol version reported by the host.
        found: Version,
    },
    /// The host did not send its initial hello message before the startup timeout.
    NoHello {
        /// Path to the host executable.
        path: PathBuf,
    },
    /// The host exited before sending its initial hello message.
    NotStarted {
        /// Path to the host executable.
        path: PathBuf,
    },
    /// The host sent a malformed wire message.
    Protocol(DecodeError),
    /// The host sent a message that was invalid in the current state (for example, an unknown ring).
    Unexpected(String),
    /// An outgoing message exceeded the wire protocol's maximum length.
    TooLarge(TooLarge),
    /// The host process exited or closed the control socket unexpectedly.
    Exited {
        /// Exit status, if available.
        status: Option<ExitStatus>,
    },
    /// Ladybird's web content process crashed.
    Crashed {
        /// Crash reason reported by Ladybird.
        reason: String,
    },
    /// Ladybird's image decoder could not decode the input.
    Decode {
        /// Failure reason reported by the decoder.
        reason: String,
    },
    /// The host did not respond to a request before its deadline.
    Timeout {
        /// Description of the operation that timed out.
        what: &'static str,
    },
    /// The renderer has already been stopped.
    Stopped,
    /// An OS or I/O call failed while managing the host connection or shared memory.
    Io {
        /// Description of the operation that failed.
        action: &'static str,
        /// Underlying OS error.
        source: io::Error,
    },
}

impl fmt::Display for LadybirdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str(
                "tgk-ladybird-host not found: install tg from a release package (which bundles \
                 the Ladybird runtime), or set TGK_LADYBIRD_HOST to a host binary (such as one \
                 built with `cargo xtask host`)",
            ),
            Self::Missing { path } => write!(f, "there is no Ladybird host at {}", path.display()),
            Self::Manifest(error) => error.fmt(f),
            Self::Spawn { path, source } => {
                write!(f, "failed to start {}: {source}", path.display())
            }
            Self::Version { path, found } => {
                let fix = if found.major > VERSION.major {
                    "update this app (built with an older tgk)"
                } else {
                    "update tg, or rebuild the host with `cargo xtask host`"
                };
                write!(
                    f,
                    "{} uses protocol {found}, but tgk requires {VERSION}: {fix}",
                    path.display()
                )
            }
            Self::NoHello { path } => {
                write!(f, "{} timed out before sending its hello", path.display())
            }
            Self::NotStarted { path } => write!(
                f,
                "{} exited before completing startup; check its log for details",
                path.display()
            ),
            Self::Protocol(error) => {
                write!(f, "invalid message from Ladybird host: {error}")
            }
            Self::Unexpected(what) => write!(f, "unexpected response from Ladybird host: {what}"),
            Self::TooLarge(error) => error.fmt(f),
            Self::Exited {
                status: Some(status),
            } => {
                write!(f, "Ladybird host exited unexpectedly ({status})")
            }
            Self::Exited { status: None } => f.write_str("Ladybird host closed its connection"),
            Self::Crashed { reason } => write!(f, "page renderer crashed: {reason}"),
            Self::Decode { reason } => write!(f, "failed to decode image: {reason}"),
            Self::Timeout { what } => {
                write!(f, "timed out waiting for Ladybird host to {what}")
            }
            Self::Stopped => f.write_str("Ladybird renderer has stopped"),
            Self::Io { action, source } => write!(f, "failed to {action}: {source}"),
        }
    }
}

impl std::error::Error for LadybirdError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Manifest(error) => Some(error),
            Self::Spawn { source, .. } | Self::Io { source, .. } => Some(source),
            Self::Protocol(error) => Some(error),
            Self::TooLarge(error) => Some(error),
            Self::NotFound
            | Self::Missing { .. }
            | Self::Version { .. }
            | Self::NoHello { .. }
            | Self::NotStarted { .. }
            | Self::Unexpected(_)
            | Self::Exited { .. }
            | Self::Crashed { .. }
            | Self::Decode { .. }
            | Self::Timeout { .. }
            | Self::Stopped => None,
        }
    }
}

impl LadybirdError {
    /// Returns `true` if the host could not be located, started, or negotiated with.
    ///
    /// Returns `false` for runtime failures from an already running host.
    #[must_use]
    pub fn is_unavailable(&self) -> bool {
        matches!(
            self,
            Self::NotFound
                | Self::Missing { .. }
                | Self::Manifest(_)
                | Self::Spawn { .. }
                | Self::Version { .. }
                | Self::NoHello { .. }
                | Self::NotStarted { .. }
        )
    }
}

impl From<TooLarge> for LadybirdError {
    fn from(error: TooLarge) -> Self {
        Self::TooLarge(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_name_the_fix() {
        assert_eq!(
            LadybirdError::NotFound.to_string(),
            "tgk-ladybird-host not found: install tg from a release package (which bundles the \
             Ladybird runtime), or set TGK_LADYBIRD_HOST to a host binary (such as one built with \
             `cargo xtask host`)"
        );
        let error = LadybirdError::Version {
            path: "/h".into(),
            found: Version { major: 9, minor: 1 },
        };
        assert_eq!(
            error.to_string(),
            format!(
                "/h uses protocol 9.1, but tgk requires {VERSION}: update this app (built with an \
                 older tgk)"
            )
        );
        let older = LadybirdError::Version {
            path: "/h".into(),
            found: Version { major: 0, minor: 9 },
        };
        assert_eq!(
            older.to_string(),
            format!(
                "/h uses protocol 0.9, but tgk requires {VERSION}: update tg, or rebuild the host \
                 with `cargo xtask host`"
            )
        );
        assert!(error.is_unavailable());
        assert!(!LadybirdError::Exited { status: None }.is_unavailable());
    }
}
