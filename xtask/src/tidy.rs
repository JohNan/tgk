//! Workspace invariants that cargo itself does not enforce.

use std::fs;
use std::path::{Path, PathBuf};

use crate::ci::LINUX_TARGETS;
use crate::nightly::FUZZ_TARGETS;
use crate::workspace_root;

#[test]
fn every_package_uses_the_workspace_lints() {
    let manifests = package_manifests();
    assert!(manifests.len() >= 2, "found only {manifests:?}");
    for manifest in manifests {
        let text = read(&manifest);
        assert!(
            text.contains("\n[lints]\nworkspace = true\n"),
            "{} must inherit the workspace lints: add `[lints]` with `workspace = true`",
            manifest.display()
        );
    }
}

#[test]
fn rust_version_is_the_pinned_toolchain() {
    let toolchain = read(&workspace_root().join("rust-toolchain.toml"));
    let manifest = read(&workspace_root().join("Cargo.toml"));
    let channel = string_value(&toolchain, "channel");
    let rust_version = string_value(&manifest, "rust-version");
    assert!(
        channel == rust_version || channel.starts_with(&format!("{rust_version}.")),
        "rust-version {rust_version} in Cargo.toml must match the toolchain {channel} \
         pinned in rust-toolchain.toml"
    );
}

#[test]
fn the_toolchain_installs_the_linux_targets() {
    let toolchain = read(&workspace_root().join("rust-toolchain.toml"));
    for target in LINUX_TARGETS {
        assert!(
            toolchain.contains(&format!("\"{target}\"")),
            "rust-toolchain.toml must list {target} under `targets`"
        );
    }
}

#[test]
fn every_fuzz_target_is_built_and_seeded() {
    let fuzz = workspace_root().join("fuzz");
    let manifest = read(&fuzz.join("Cargo.toml"));
    let mut sources: Vec<String> = fs::read_dir(fuzz.join("fuzz_targets"))
        .expect("fuzz/fuzz_targets is readable")
        .map(|entry| entry.expect("fuzz/fuzz_targets is readable").file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    sources.sort();
    let mut expected: Vec<String> = FUZZ_TARGETS
        .iter()
        .map(|target| format!("{target}.rs"))
        .collect();
    expected.sort();
    assert_eq!(
        sources, expected,
        "fuzz/fuzz_targets must hold exactly the targets xtask runs"
    );
    for target in FUZZ_TARGETS {
        assert!(
            manifest.contains(&format!(
                "[[bin]]\nname = \"{target}\"\npath = \"fuzz_targets/{target}.rs\"\n"
            )),
            "fuzz/Cargo.toml must build {target}"
        );
        let seeds = fs::read_dir(fuzz.join("seeds").join(target))
            .unwrap_or_else(|error| panic!("fuzz/seeds/{target}: {error}"));
        assert!(seeds.count() > 0, "fuzz/seeds/{target} has no seeds");
    }
}

#[test]
fn the_test_random_number_generators_are_the_same() {
    let copies = ["tgk-core", "tgk-protocol", "tgk-term", "tgk"].map(|krate| {
        workspace_root()
            .join("crates")
            .join(krate)
            .join("src/test_rng.rs")
    });
    let first = read(&copies[0]);
    for copy in &copies[1..] {
        assert!(
            read(copy) == first,
            "{} must be a copy of {}",
            copy.display(),
            copies[0].display()
        );
    }
}

fn package_manifests() -> Vec<PathBuf> {
    let root = workspace_root();
    let mut manifests = vec![root.join("xtask/Cargo.toml")];
    let crates = fs::read_dir(root.join("crates")).expect("crates/ is readable");
    for entry in crates {
        let path = entry.expect("crates/ is readable").path();
        if path.is_dir() {
            manifests.push(path.join("Cargo.toml"));
        }
    }
    manifests
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// Reads the first `key = "value"` line from simple hand-written TOML files.
fn string_value<'a>(toml: &'a str, key: &str) -> &'a str {
    toml.lines()
        .find_map(|line| {
            line.strip_prefix(key)?
                .trim_start()
                .strip_prefix('=')?
                .trim()
                .strip_prefix('"')?
                .strip_suffix('"')
        })
        .unwrap_or_else(|| panic!("no `{key} = \"…\"` line"))
}
