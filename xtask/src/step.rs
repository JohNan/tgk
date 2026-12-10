//! External command runner that echoes each command so failures can be reproduced by hand.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::Error;

#[derive(Debug, Clone)]
pub(crate) struct Step {
    title: String,
    program: Program,
    args: Vec<String>,
    env: Vec<(&'static str, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Program {
    /// Uses the `CARGO` running this task so every step shares the same toolchain.
    Cargo,
    /// Runs a binary from `PATH` with cargo/rustup env vars stripped, so external builds like
    /// Ladybird use their own pinned Rust toolchain instead of inheriting tgk's.
    Named(&'static str),
}

impl Step {
    pub(crate) fn cargo(
        title: impl Into<String>,
        args: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Self {
        Self::new(title.into(), Program::Cargo, args)
    }

    pub(crate) fn program(
        title: impl Into<String>,
        program: &'static str,
        args: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Self {
        Self::new(title.into(), Program::Named(program), args)
    }

    fn new(
        title: String,
        program: Program,
        args: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Self {
        Self {
            title,
            program,
            args: args
                .into_iter()
                .map(|arg| arg.as_ref().to_owned())
                .collect(),
            env: Vec::new(),
        }
    }

    pub(crate) fn env(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.env.push((name, value.into()));
        self
    }

    pub(crate) fn title(&self) -> &str {
        &self.title
    }

    pub(crate) fn command(&self, root: &Path) -> Command {
        let mut command = match self.program {
            Program::Cargo => Command::new(cargo()),
            Program::Named(name) => {
                let mut command = Command::new(name);
                for (name, _) in std::env::vars_os() {
                    if set_by_cargo(&name) {
                        command.env_remove(name);
                    }
                }
                command
            }
        };
        command
            .args(&self.args)
            .envs(self.env.iter().map(|(name, value)| (name, value)))
            .current_dir(root);
        command
    }

    pub(crate) fn announce(&self) {
        eprintln!("\n==> {}\n$ {self}", self.title);
    }

    /// Runs the step with inherited stdio and returns its elapsed duration.
    pub(crate) fn run(&self, root: &Path) -> Result<Duration, Error> {
        self.announce();
        let started = Instant::now();
        let status = self
            .command(root)
            .status()
            .map_err(|source| self.spawn_error(source))?;
        if status.success() {
            Ok(started.elapsed())
        } else {
            Err(self.failure(status))
        }
    }

    /// Runs the step and captures stdout, printing output to stderr only on failure.
    pub(crate) fn output(&self, root: &Path) -> Result<String, Error> {
        let output = self
            .command(root)
            .output()
            .map_err(|source| self.spawn_error(source))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            eprint!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            Err(self.failure(output.status))
        }
    }

    /// Runs the step silently, echoing output only if it fails.
    pub(crate) fn quiet(&self, root: &Path) -> Result<(), Error> {
        self.output(root).map(drop)
    }

    pub(crate) fn spawn_error(&self, source: std::io::Error) -> Error {
        Error::Spawn {
            command: self.to_string(),
            source,
        }
    }

    pub(crate) fn failure(&self, status: std::process::ExitStatus) -> Error {
        Error::Failed {
            step: self.title.clone(),
            command: self.to_string(),
            status,
        }
    }
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (name, value) in &self.env {
            write!(f, "{name}={} ", quoted(value))?;
        }
        f.write_str(match self.program {
            Program::Cargo => "cargo",
            Program::Named(name) => name,
        })?;
        for arg in &self.args {
            write!(f, " {}", quoted(arg))?;
        }
        Ok(())
    }
}

pub(crate) fn run_all(task: &str, steps: &[Step], root: &Path) -> Result<(), Error> {
    let mut timings = Vec::with_capacity(steps.len());
    for step in steps {
        timings.push((step.title().to_owned(), step.run(root)?));
    }
    report(task, &timings);
    Ok(())
}

pub(crate) fn report(task: &str, timings: &[(String, Duration)]) {
    let total: Duration = timings.iter().map(|(_, elapsed)| *elapsed).sum();
    eprintln!("\n==> cargo xtask {task} passed in {}", seconds(total));
    for (title, elapsed) in timings {
        eprintln!("{:>10}  {title}", seconds(*elapsed));
    }
}

pub(crate) fn succeeds(program: impl AsRef<OsStr>, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .current_dir(crate::workspace_root())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Identifies cargo/rustup env vars injected into child processes while preserving user-level
/// `CARGO_HOME` and `RUSTUP_HOME`.
fn set_by_cargo(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    name.starts_with("RUSTUP_TOOLCHAIN") || (name.starts_with("CARGO") && name != "CARGO_HOME")
}

pub(crate) fn cargo() -> OsString {
    std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into())
}

fn seconds(duration: Duration) -> String {
    format!("{:.1} s", duration.as_secs_f64())
}

fn quoted(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"%+,-./:=@_".contains(&byte));
    if plain {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}
