//! Platform-specific user directories for `tgk`.

use std::ffi::OsString;
use std::path::PathBuf;

/// A platform-standard user directory owned by `tgk`.
///
/// ```
/// use std::ffi::OsString;
/// use std::path::PathBuf;
///
/// use tgk_core::UserDirectory;
///
/// let home = |name: &str| (name == "HOME").then(|| OsString::from("/home/me"));
/// assert_eq!(
///     UserDirectory::Cache.path_from(home, false),
///     Some(PathBuf::from("/home/me/.cache/tgk"))
/// );
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum UserDirectory {
    /// Cache directory for regenerable files: `~/Library/Caches/tgk` on macOS,
    /// or `$XDG_CACHE_HOME/tgk` (falling back to `~/.cache/tgk`) elsewhere.
    Cache,
}

impl UserDirectory {
    /// Resolves this directory from the current process environment.
    ///
    /// Returns `None` if the relevant environment variables are unset or relative.
    #[must_use]
    pub fn path(self) -> Option<PathBuf> {
        self.path_from(|name| std::env::var_os(name), cfg!(target_os = "macos"))
    }

    /// Resolves this directory using a custom environment lookup `var`.
    ///
    /// Uses macOS conventions when `macos` is `true` and the XDG Base Directory
    /// specification otherwise. Per XDG rules, relative paths are ignored.
    #[must_use]
    pub fn path_from(self, var: impl Fn(&str) -> Option<OsString>, macos: bool) -> Option<PathBuf> {
        let absolute = |name| {
            var(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        let base = match (self, macos) {
            (Self::Cache, true) => absolute("HOME")?.join("Library").join("Caches"),
            (Self::Cache, false) => {
                absolute("XDG_CACHE_HOME").or_else(|| Some(absolute("HOME")?.join(".cache")))?
            }
        };
        Some(base.join("tgk"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn variables(
        pairs: &'static [(&'static str, &'static str)],
    ) -> impl Fn(&str) -> Option<OsString> + Copy {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(value))
        }
    }

    #[test]
    fn directories_follow_the_platform() {
        let home = variables(&[("HOME", "/home/me")]);
        let path = |directory: UserDirectory, var, macos| directory.path_from(var, macos);
        assert_eq!(
            path(UserDirectory::Cache, home, true),
            Some(PathBuf::from("/home/me/Library/Caches/tgk"))
        );
        assert_eq!(
            path(UserDirectory::Cache, home, false),
            Some(PathBuf::from("/home/me/.cache/tgk"))
        );
        let xdg = variables(&[("HOME", "/home/me"), ("XDG_CACHE_HOME", "/cache")]);
        assert_eq!(
            path(UserDirectory::Cache, xdg, false),
            Some(PathBuf::from("/cache/tgk"))
        );
        // macOS ignores XDG_CACHE_HOME.
        assert_eq!(
            path(UserDirectory::Cache, xdg, true),
            Some(PathBuf::from("/home/me/Library/Caches/tgk"))
        );
        // Per the XDG spec, relative paths are ignored.
        let relative = variables(&[("HOME", "home"), ("XDG_CACHE_HOME", "cache")]);
        assert_eq!(path(UserDirectory::Cache, relative, true), None);
        assert_eq!(path(UserDirectory::Cache, relative, false), None);
    }
}
