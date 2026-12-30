//! `cargo xtask ci`: runs every check that gates a commit.

use std::path::Path;

use crate::host::{self, Ladybird};
use crate::step::{self, Step, cargo};
use crate::{Error, workspace_root};

/// Linux targets cross-checked by clippy on every host so Linux-only code stays clean during
/// macOS development. Keep these in sync with `rust-toolchain.toml` (enforced by a tidy test).
pub(crate) const LINUX_TARGETS: [&str; 2] =
    ["aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu"];

pub(crate) fn run() -> Result<(), Error> {
    require_cargo_deny()?;
    let host_path = match Ladybird::locate(None) {
        Ok(_) => Some(host::developer_host()?),
        Err(reason) => {
            eprintln!("note: skipping Ladybird host build and host-dependent tests ({reason})");
            None
        }
    };
    step::run_all("ci", &steps(host_path.as_deref())?, workspace_root())
}

fn steps(host_path: Option<&Path>) -> Result<Vec<Step>, Error> {
    let mut steps = vec![
        Step::cargo("formatting", ["fmt", "--all", "--check"]),
        Step::cargo("lints", [&CLIPPY[..], &DENY_WARNINGS].concat()),
    ];
    let mut tests = Step::cargo(
        "tests",
        ["test", "--workspace", "--all-features", "--locked"],
    );
    if let Some(path) = host_path {
        steps.push(host::build_step());
        tests = host::naming(tests, path)?;
    }
    steps.extend([
        tests,
        Step::cargo(
            "documentation",
            [
                "doc",
                "--workspace",
                "--no-deps",
                "--all-features",
                "--locked",
            ],
        )
        .env("RUSTDOCFLAGS", "-D warnings"),
        Step::cargo("dependency policy", ["deny", "--locked", "check"]),
        // Catch crates that rely on files outside their own directory: they build in the
        // workspace, but fail once packaged for crates.io.
        Step::cargo(
            "crates.io packages",
            [
                "publish",
                "--workspace",
                "--dry-run",
                "--allow-dirty",
                "--locked",
            ],
        ),
    ]);
    // Hold Linux-only code to the same warning-free clippy bar as the host platform.
    steps.extend(LINUX_TARGETS.map(|target| {
        Step::cargo(
            format!("lints for {target}"),
            [&CLIPPY[..], &["--target", target], &DENY_WARNINGS].concat(),
        )
    }));
    Ok(steps)
}

const CLIPPY: [&str; 5] = [
    "clippy",
    "--workspace",
    "--all-targets",
    "--all-features",
    "--locked",
];

const DENY_WARNINGS: [&str; 3] = ["--", "-D", "warnings"];

fn require_cargo_deny() -> Result<(), Error> {
    if step::succeeds(cargo(), &["deny", "--version"]) {
        Ok(())
    } else {
        Err(Error::MissingTool {
            tool: "cargo-deny".to_owned(),
            install: "cargo install --locked cargo-deny".to_owned(),
        })
    }
}
