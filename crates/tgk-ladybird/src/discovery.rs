//! Locating the `tgk-ladybird-host` executable; see [`locate`] for the lookup order.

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
    /// Found in the runtime of an installed `tg` on `PATH`.
    Installed {
        /// Version string from the installed runtime's manifest.
        version: String,
    },
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Named => f.write_str("named"),
            Self::Environment => f.write_str("TGK_LADYBIRD_HOST"),
            Self::Bundled { version } => write!(f, "bundled runtime {version}"),
            Self::Installed { version } => write!(f, "installed runtime {version}"),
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
/// Searches in this order:
/// 1. `named` (set via [`LadybirdOptions::host`](fn@crate::LadybirdOptions::host)).
/// 2. The `TGK_LADYBIRD_HOST` environment variable (ignored when empty).
/// 3. A runtime bundled next to the running executable (`../libexec/tgk/runtime` relative to
///    `bin/`, as packaged with `tg`).
/// 4. The runtime of the first `tg` on `PATH` that has one.
///
/// If `named` or `TGK_LADYBIRD_HOST` is set and points to a missing file, this returns an error
/// instead of falling through to the next step.
///
/// # Errors
///
/// Returns [`LadybirdError::Missing`] if the chosen host file does not exist,
/// [`LadybirdError::NotFound`] if no host is configured and no runtime is found, or
/// [`LadybirdError::Manifest`] if a discovered runtime's `manifest.json` is unreadable or invalid.
pub fn locate(named: Option<&Path>) -> Result<HostLocation, LadybirdError> {
    locate_with(
        named,
        std::env::var_os("TGK_LADYBIRD_HOST"),
        runtime::bundled_directory().as_deref(),
        runtime::installed_directory().as_deref(),
    )
}

fn locate_with(
    named: Option<&Path>,
    environment: Option<OsString>,
    bundled: Option<&Path>,
    installed: Option<&Path>,
) -> Result<HostLocation, LadybirdError> {
    let (path, origin) = match (named, environment.filter(|value| !value.is_empty())) {
        (Some(path), _) => (path.to_owned(), Origin::Named),
        (None, Some(value)) => (PathBuf::from(value), Origin::Environment),
        (None, None) => {
            let directory = bundled.or(installed).ok_or(LadybirdError::NotFound)?;
            let runtime = Runtime::read(directory).map_err(LadybirdError::Manifest)?;
            let version = runtime.manifest.version.clone();
            let origin = if bundled.is_some() {
                Origin::Bundled { version }
            } else {
                Origin::Installed { version }
            };
            (runtime.host(), origin)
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
        let found = locate_with(Some(&host), Some(other.clone().into()), bundled, None).unwrap();
        assert_eq!((found.path, found.origin), (host.clone(), Origin::Named));
        let found = locate_with(None, Some(host.clone().into()), bundled, None).unwrap();
        assert_eq!((found.path, found.origin), (host, Origin::Environment));
        assert_eq!(Origin::Environment.to_string(), "TGK_LADYBIRD_HOST");
        assert!(matches!(
            locate_with(None, Some(other.clone().into()), bundled, None),
            Err(LadybirdError::Missing { path }) if path == other
        ));
        // Treat an empty environment variable as unset.
        let found = locate_with(None, Some(OsString::new()), bundled, None).unwrap();
        assert_eq!(found.path, carried.host());
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn the_runtime_a_package_carries_is_found_through_its_manifest() {
        let directory = scratch("carried");
        let carried = put(&directory.join("runtime"), &manifest());
        let bundled = Some(carried.directory.as_path());
        let found = locate_with(None, None, bundled, None).unwrap();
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
        let installed = put(&directory.join("installed"), &manifest());
        let elsewhere = Some(installed.directory.as_path());
        let found = locate_with(None, None, bundled, elsewhere).unwrap();
        assert_eq!(found.path, carried.host());
        let found = locate_with(None, None, None, elsewhere).unwrap();
        assert_eq!(found.path, installed.host());
        assert_eq!(
            found.origin.to_string(),
            format!("installed runtime {}", installed.manifest.version)
        );
        std::fs::remove_file(carried.host()).unwrap();
        assert!(matches!(
            locate_with(None, None, bundled, None),
            Err(LadybirdError::Missing { path }) if path == carried.host()
        ));
        std::fs::remove_file(carried.directory.join(runtime::MANIFEST)).unwrap();
        assert!(matches!(
            locate_with(None, None, bundled, None),
            Err(LadybirdError::Manifest(_))
        ));
        assert!(matches!(
            locate_with(None, None, None, None),
            Err(LadybirdError::NotFound)
        ));
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
