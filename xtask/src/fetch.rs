//! Shared helpers for downloading upstream files with `curl` and formatting generated Rust
//! source with `rustfmt`.

use std::io::{self, Write as _};
use std::process::Stdio;

use crate::step::Step;
use crate::{Error, workspace_root};

const CURL_ARGS: [&str; 6] = [
    "--fail",
    "--silent",
    "--show-error",
    "--location",
    "--proto",
    "=https",
];

const RUSTFMT_ARGS: [&str; 4] = ["--edition", "2024", "--emit", "stdout"];

pub(crate) fn download(url: &str, what: &str) -> Result<Vec<u8>, Error> {
    let step = Step::program(
        format!("downloading {what}"),
        "curl",
        CURL_ARGS.iter().copied().chain([url]),
    );
    eprintln!("$ {step}");
    let output = step
        .command(workspace_root())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|source| match source.kind() {
            io::ErrorKind::NotFound => Error::MissingTool {
                tool: "curl".to_owned(),
                install: "your system package manager".to_owned(),
            },
            _ => step.spawn_error(source),
        })?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(step.failure(output.status))
    }
}

pub(crate) fn rustfmt(source: &str, what: &str) -> Result<String, Error> {
    let step = Step::program(format!("formatting {what}"), "rustfmt", RUSTFMT_ARGS);
    let mut child = step
        .command(workspace_root())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|source| step.spawn_error(source))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(source.as_bytes())
            .map_err(|source| Error::Io {
                action: "write to rustfmt".to_owned(),
                source,
            })?;
    }
    let output = child.wait_with_output().map_err(|source| Error::Io {
        action: "read from rustfmt".to_owned(),
        source,
    })?;
    if !output.status.success() {
        return Err(step.failure(output.status));
    }
    String::from_utf8(output.stdout).map_err(|_| Error::Io {
        action: format!("read {what} from rustfmt"),
        source: io::Error::new(io::ErrorKind::InvalidData, "rustfmt wrote invalid UTF-8"),
    })
}
