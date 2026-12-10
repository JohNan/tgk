//! `cargo xtask linux`: runs an xtask inside the Ubuntu 24.04 build container defined in
//! `packaging/linux/Dockerfile` (for `x86_64` or `arm64`).
//!
//! The container runs as the invoking user with the workspace mounted at `/tgk`, build outputs
//! redirected to `target/linux-<arch>`, and a per-architecture Docker volume caching Ladybird's
//! clone/build and Cargo downloads across runs.

use std::path::Path;
use std::str::FromStr;

use crate::files::{self, text};
use crate::step::{self, Step};
use crate::{Error, host, workspace_root};

const DOCKERFILE: &str = "packaging/linux/Dockerfile";

/// Minimal build context containing only the files `COPY`'d by the Dockerfile.
const CONTEXT: &str = "target/linux-image";

#[derive(Debug, Clone, Copy)]
pub(crate) enum Architecture {
    X86_64,
    Arm64,
}

impl Architecture {
    fn name(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Arm64 => "arm64",
        }
    }

    fn platform(self) -> &'static str {
        match self {
            Self::X86_64 => "linux/amd64",
            Self::Arm64 => "linux/arm64",
        }
    }

    /// Pin the single-platform Ubuntu 24.04 digest rather than the multi-arch manifest index:
    /// Docker's legacy builder can mistakenly reuse another architecture's cached image for an
    /// index digest.
    fn base(self) -> &'static str {
        match self {
            Self::X86_64 => {
                "docker.io/library/ubuntu:24.04@sha256:\
                 b7521181b30c566b297c6b60a0a59124213353c05552c67c76285ffef2866486"
            }
            Self::Arm64 => {
                "docker.io/library/ubuntu:24.04@sha256:\
                 0441d7a15b4d567b3e581c598cea45bd2f38cb2834c3b706550c8bebf075064f"
            }
        }
    }

    fn image(self) -> String {
        format!("tgk-linux-build-{}", self.name())
    }

    fn target(self) -> String {
        format!("target/linux-{}", self.name())
    }

    fn cache(self) -> String {
        format!("tgk-linux-{}-cache", self.name())
    }
}

impl FromStr for Architecture {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, String> {
        match name {
            "x86_64" => Ok(Self::X86_64),
            "arm64" => Ok(Self::Arm64),
            _ => Err(format!(
                "unsupported architecture {name:?} (expected x86_64 or arm64)"
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Options {
    pub(crate) architecture: Architecture,
    pub(crate) task: Vec<String>,
}

pub(crate) fn run(options: &Options) -> Result<(), Error> {
    require_docker()?;
    let root = files::root()?;
    let context = root.join(CONTEXT);
    files::fresh(&context)?;
    files::copy(
        &root.join("rust-toolchain.toml"),
        &context.join("rust-toolchain.toml"),
    )?;
    let architecture = options.architecture;
    build_step(&root, &context, &host::pinned_revision()?, architecture)?.run(&root)?;
    // Pre-create the bind-mount directory so Docker doesn't create it owned by root.
    files::create_dir(&root.join(architecture.target()))?;
    let user = format!("{}:{}", id("-u")?, id("-g")?);
    run_step(&root, &user, architecture, &options.task)?.run(&root)?;
    Ok(())
}

fn require_docker() -> Result<(), Error> {
    if !step::succeeds("docker", &["--version"]) {
        return Err(Error::MissingTool {
            tool: "Docker".to_owned(),
            install: "brew install colima docker".to_owned(),
        });
    }
    if step::succeeds("docker", &["info"]) {
        Ok(())
    } else {
        Err(Error::NotRunning {
            service: "the Docker engine",
            start: "colima start",
        })
    }
}

fn build_step(
    root: &Path,
    context: &Path,
    revision: &str,
    architecture: Architecture,
) -> Result<Step, Error> {
    Ok(Step::program(
        "building Linux container image",
        "docker",
        [
            "build",
            "--platform",
            architecture.platform(),
            "--tag",
            &architecture.image(),
            "--file",
            text(&root.join(DOCKERFILE))?,
            "--build-arg",
            &format!("BASE={}", architecture.base()),
            "--build-arg",
            &format!("LADYBIRD_REVISION={revision}"),
            text(context)?,
        ],
    ))
}

fn run_step(
    root: &Path,
    user: &str,
    architecture: Architecture,
    task: &[String],
) -> Result<Step, Error> {
    let workspace = format!("{}:/tgk", text(root)?);
    let target = format!("{}:/tgk/target", text(&root.join(architecture.target()))?);
    let cache = format!("{}:/home/tgk/.cache", architecture.cache());
    let image = architecture.image();
    let mut args = vec![
        "run",
        "--rm",
        "--init",
        "--platform",
        architecture.platform(),
        "--user",
        user,
        "--volume",
        &workspace,
        "--volume",
        &target,
        "--volume",
        &cache,
        // Forward an optional vcpkg binary cache into the container.
        "--env",
        "VCPKG_BINARY_SOURCES",
        "--workdir",
        "/tgk",
        &image,
        "cargo",
        "xtask",
    ];
    args.extend(task.iter().map(String::as_str));
    Ok(Step::program(
        format!(
            "running `cargo xtask {}` in Linux container",
            task.join(" ")
        ),
        "docker",
        args,
    ))
}

fn id(option: &str) -> Result<String, Error> {
    Ok(
        Step::program("reading current user/group ID", "id", [option])
            .output(workspace_root())?
            .trim()
            .to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dockerfile_is_where_the_task_builds_it_from() {
        let dockerfile = files::read(&workspace_root().join(DOCKERFILE)).unwrap();
        for argument in ["ARG BASE\nFROM ${BASE}\n", "ARG LADYBIRD_REVISION\n"] {
            assert!(dockerfile.contains(argument), "{dockerfile}");
        }
        assert!(
            dockerfile.contains("COPY rust-toolchain.toml "),
            "{dockerfile}"
        );
    }
}
