//! `cargo xtask gen-licenses`: collects third-party Rust crate licenses for `tg --licenses`.
//!
//! Walks all normal (non-dev, non-build) dependencies of `tg` across all platforms from
//! `Cargo.lock`. Prefers the MIT license whenever a crate offers it; otherwise includes the
//! crate's sole license (plus any `NOTICE` file for Apache-2.0).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use tgk_core::json::Json;

use crate::step::Step;
use crate::{Error, files, workspace_root, write_generated};

pub(crate) const FILE: &str = "crates/tg/src/licenses/crates.txt";

pub(crate) fn run(check: bool) -> Result<(), Error> {
    write_generated(FILE, notices()?.as_bytes(), check, "gen-licenses")
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Crate {
    name: String,
    version: String,
    authors: Vec<String>,
    license: Option<String>,
    directory: PathBuf,
}

fn notices() -> Result<String, Error> {
    let metadata = Step::cargo(
        "reading tg crate dependencies",
        ["metadata", "--format-version", "1", "--locked"],
    )
    .output(workspace_root())?;
    let metadata = Json::parse(&metadata).map_err(|error| {
        Error::Licenses(format!("cargo metadata returned invalid JSON: {error}"))
    })?;
    let mut text = String::from(
        "The crates tg is built from, and their licenses: the MIT license wherever a crate offers \
         it.\n",
    );
    for package in crates(&metadata)? {
        let license = license_text(&package)?;
        let heading = format!("{} {}", package.name, package.version);
        let _ = write!(
            text,
            "\n{heading}\n{}\n\n",
            "-".repeat(heading.chars().count())
        );
        if !package.authors.is_empty() {
            let _ = write!(text, "By {}.\n\n", package.authors.join(", "));
        }
        let _ = writeln!(text, "{license}");
    }
    Ok(text)
}

/// Collects all non-workspace crates reachable from `tg` via normal dependencies.
fn crates(metadata: &Json) -> Result<BTreeSet<Crate>, Error> {
    let malformed = || Error::Licenses("unexpected cargo metadata format".to_owned());
    let strings = |json: Option<&Json>| -> Vec<String> {
        json.and_then(Json::as_array)
            .unwrap_or_default()
            .iter()
            .filter_map(|value| value.as_str().map(str::to_owned))
            .collect()
    };
    let members: BTreeSet<String> = strings(metadata.get("workspace_members"))
        .into_iter()
        .collect();
    let mut packages = BTreeMap::new();
    for package in metadata
        .get("packages")
        .and_then(Json::as_array)
        .ok_or_else(malformed)?
    {
        let field = |name: &str| {
            package
                .get(name)
                .and_then(Json::as_str)
                .map(str::to_owned)
                .ok_or_else(malformed)
        };
        let manifest = PathBuf::from(field("manifest_path")?);
        let directory = manifest.parent().ok_or_else(malformed)?.to_owned();
        packages.insert(
            field("id")?,
            Crate {
                name: field("name")?,
                version: field("version")?,
                authors: strings(package.get("authors")),
                license: field("license").ok(),
                directory,
            },
        );
    }
    // Keep only normal dependencies (kind == null), excluding build and dev dependencies.
    let mut dependencies: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let nodes = metadata
        .get("resolve")
        .and_then(|resolve| resolve.get("nodes"))
        .and_then(Json::as_array)
        .ok_or_else(malformed)?;
    for node in nodes {
        let id = node
            .get("id")
            .and_then(Json::as_str)
            .ok_or_else(malformed)?;
        let built_in = node
            .get("deps")
            .and_then(Json::as_array)
            .unwrap_or_default()
            .iter()
            .filter(|dependency| {
                dependency
                    .get("dep_kinds")
                    .and_then(Json::as_array)
                    .unwrap_or_default()
                    .iter()
                    .any(|kind| matches!(kind.get("kind"), None | Some(Json::Null)))
            })
            .filter_map(|dependency| dependency.get("pkg").and_then(Json::as_str))
            .map(str::to_owned)
            .collect();
        dependencies.insert(id.to_owned(), built_in);
    }
    let tg = packages
        .iter()
        .find(|(id, package)| package.name == "tg" && members.contains(*id))
        .map(|(id, _)| id.clone())
        .ok_or_else(malformed)?;
    let mut seen = BTreeSet::new();
    let mut waiting = vec![tg];
    while let Some(id) = waiting.pop() {
        if seen.insert(id.clone()) {
            waiting.extend(dependencies.get(&id).cloned().unwrap_or_default());
        }
    }
    Ok(seen
        .into_iter()
        .filter(|id| !members.contains(id))
        .filter_map(|id| packages.remove(&id))
        .collect())
}

#[derive(Debug, Clone, Copy)]
enum Printed<'a> {
    Mit,
    Sole(&'a str),
}

/// Picks which license to include for an SPDX expression: MIT if offered, or the single license
/// if there is only one. Rejects conjunctive (`AND`) expressions and multi-license choices
/// without MIT so they are handled explicitly if ever added.
fn printed(expression: &str) -> Result<Printed<'_>, String> {
    if expression.contains(" AND ") {
        return Err(format!(
            "conjunctive license expression ({expression}) is not supported yet"
        ));
    }
    let offered: Vec<&str> = expression
        .split(" OR ")
        // Support legacy `/` separators such as `MIT/Apache-2.0`.
        .flat_map(|choice| choice.split('/'))
        .map(|choice| choice.trim_matches(|c: char| c == '(' || c == ')' || c.is_whitespace()))
        .collect();
    match offered[..] {
        [sole] => Ok(Printed::Sole(sole)),
        _ if offered.contains(&"MIT") => Ok(Printed::Mit),
        _ => Err(format!(
            "license choice ({expression}) does not include MIT"
        )),
    }
}

fn license_text(package: &Crate) -> Result<String, Error> {
    let refused = |problem: String| {
        Error::Licenses(format!("{} {}: {problem}", package.name, package.version))
    };
    let expression = package
        .license
        .as_deref()
        .ok_or_else(|| refused("manifest has no license field".to_owned()))?;
    let printed = printed(expression).map_err(refused)?;
    let shipped = files::read_dir(&package.directory)?;
    let named = |prefix: &str| -> Vec<&Path> {
        shipped
            .iter()
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.to_ascii_lowercase().starts_with(prefix))
            })
            .map(PathBuf::as_path)
            .collect()
    };
    let file = match printed {
        Printed::Mit => named("license-mit")
            .first()
            .copied()
            .ok_or_else(|| refused("no LICENSE-MIT file found".to_owned()))?,
        Printed::Sole(license) => {
            let licenses = named("license");
            let [file] = licenses[..] else {
                return Err(refused(format!(
                    "found {} license files; cannot determine which one is {license}",
                    licenses.len()
                )));
            };
            file
        }
    };
    let mut text = plain(&files::read(file)?);
    if let Printed::Sole(license) = printed
        && license.starts_with("Apache-2.0")
    {
        for notice in named("notice") {
            let _ = write!(text, "\n\n{}", plain(&files::read(notice)?));
        }
    }
    Ok(text)
}

fn plain(text: &str) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    lines.join("\n").trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_licenses_in_the_repository_are_current() {
        let current = std::fs::read_to_string(workspace_root().join(FILE)).unwrap();
        assert!(
            current == notices().unwrap(),
            "{FILE} is out of date; regenerate it with `cargo xtask gen-licenses`"
        );
        for name in ["bitflags", "bpaf", "miniz_oxide", "rustix"] {
            assert!(current.contains(&format!("\n{name} ")), "{name}");
        }
        assert!(current.contains("Permission is hereby granted, free of charge"));
    }
}
