//! Locating the `tgk-ladybird-host` executable.
//!
//! Checks an explicit path first, then `TGK_LADYBIRD_HOST`, and finally the bundled runtime
//! packaged alongside the running executable.

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::error::LadybirdError;
use crate::runtime::{self, Runtime};

/// Where a `tgk-ladybird-host` binary was found.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Origin {
    /// Passed explicitly by the caller.
    Named,
    /// Configured via the `TGK_LADYBIRD_HOST` environment variable.
    Environment,
    /// Found in the runtime bundled alongside the executable.
    Bundled {
        /// Version string from the bundled runtime's manifest.
        version: String,
    },
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Named => f.write_str("named"),
            Self::Environment => f.write_str("TGK_LADYBIRD_HOST"),
            Self::Bundled { version } => write!(f, "bundled runtime {version}"),
        }
    }
}

/// Path to a `tgk-ladybird-host` executable together with how it was discovered.
#[derive(Debug, Clone, PartialEq)]
pub struct HostLocation {
    /// Path to the host executable.
    pub path: PathBuf,
    /// How the executable was found.
    pub origin: Origin,
}

/// Locates `tgk-ladybird-host`.
///
/// Checks `named` first, then `TGK_LADYBIRD_HOST`, and finally the bundled runtime next to the
/// executable. If an explicit path or environment variable is set but points to a missing file,
/// this returns an error rather than falling back to the bundled runtime.
///
/// # Errors
///
/// Returns an error if the chosen host file does not exist, if no host is configured and no
/// bundled runtime is present, or if the bundled runtime's manifest is unreadable or invalid.
pub fn locate(named: Option<&Path>) -> Result<HostLocation, LadybirdError> {
    locate_with(
        named,
        std::env::var_os("TGK_LADYBIRD_HOST"),
        runtime::bundled_directory().as_deref(),
    )
}

fn locate_with(
    named: Option<&Path>,
    environment: Option<OsString>,
    bundled: Option<&Path>,
) -> Result<HostLocation, LadybirdError> {
    let (path, origin) = match (named, environment.filter(|value| !value.is_empty())) {
        (Some(path), _) => (path.to_owned(), Origin::Named),
        (None, Some(value)) => (PathBuf::from(value), Origin::Environment),
        (None, None) => {
            let runtime = Runtime::read(bundled.ok_or(LadybirdError::NotFound)?)
                .map_err(LadybirdError::Manifest)?;
            let version = runtime.manifest.version.clone();
            (runtime.host(), Origin::Bundled { version })
        }
    };
    if path.is_file() {
        Ok(HostLocation { path, origin })
    } else {
        Err(LadybirdError::Missing { path })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::tests::{manifest, put, scratch};

    #[test]
    fn a_named_host_comes_first_and_must_exist() {
        let directory = scratch("named");
        let host = directory.join("host");
        std::fs::write(&host, b"").unwrap();
        let other = directory.join("other");
        let carried = put(&directory.join("runtime"), &manifest());
        let bundled = Some(carried.directory.as_path());
        let found = locate_with(Some(&host), Some(other.clone().into()), bundled).unwrap();
        assert_eq!((found.path, found.origin), (host.clone(), Origin::Named));
        let found = locate_with(None, Some(host.clone().into()), bundled).unwrap();
        assert_eq!((found.path, found.origin), (host, Origin::Environment));
        assert_eq!(Origin::Environment.to_string(), "TGK_LADYBIRD_HOST");
        assert!(matches!(
            locate_with(None, Some(other.clone().into()), bundled),
            Err(LadybirdError::Missing { path }) if path == other
        ));
        // Treat an empty environment variable as unset.
        let found = locate_with(None, Some(OsString::new()), bundled).unwrap();
        assert_eq!(found.path, carried.host());
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn the_runtime_a_package_carries_is_found_through_its_manifest() {
        let directory = scratch("carried");
        let carried = put(&directory.join("runtime"), &manifest());
        let bundled = Some(carried.directory.as_path());
        let found = locate_with(None, None, bundled).unwrap();
        assert_eq!(found.path, carried.host());
        assert_eq!(
            found.origin,
            Origin::Bundled {
                version: carried.manifest.version.clone()
            }
        );
        assert_eq!(
            found.origin.to_string(),
            format!("bundled runtime {}", carried.manifest.version)
        );
        std::fs::remove_file(carried.host()).unwrap();
        assert!(matches!(
            locate_with(None, None, bundled),
            Err(LadybirdError::Missing { path }) if path == carried.host()
        ));
        std::fs::remove_file(carried.directory.join(runtime::MANIFEST)).unwrap();
        assert!(matches!(
            locate_with(None, None, bundled),
            Err(LadybirdError::Manifest(_))
        ));
        assert!(matches!(
            locate_with(None, None, None),
            Err(LadybirdError::NotFound)
        ));
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
