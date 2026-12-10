//! macOS packaging: signing and notarizing `tg`, creating the zip with `ditto`, verifying under
//! Gatekeeper quarantine, and rendering the Homebrew cask.

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::files::text;
use crate::runtime::{self, Signing};
use crate::step::Step;
use crate::{Error, workspace_root};

pub(super) const CASK: &str = "packaging/homebrew/tgk.rb";
const IDENTIFIER: &str = "dev.tgk.tg";

/// Maximum time to poll Gatekeeper after notarizing `tg`. Standalone binaries can't carry a
/// stapled ticket, so Gatekeeper checks Apple's servers online and propagation can take a few
/// minutes.
const TICKET_WAIT: Duration = Duration::from_mins(15);

pub(super) fn sign_tg(tg: &Path, signing: &Signing, work: &Path) -> Result<(), Error> {
    runtime::codesign_step(
        "signing tg",
        signing,
        &["--options", "runtime", "--identifier", IDENTIFIER],
        &[tg.to_owned()],
    )?
    .quiet(work)?;
    Step::program(
        "verifying tg signature",
        "codesign",
        ["--verify", "--strict", text(tg)?],
    )
    .quiet(work)
}

/// Ensures `tg` and the runtime's `Ladybird.app` were signed by the same Apple team, and when
/// notarizing, that the runtime bundle already has a valid stapled ticket.
pub(super) fn check_signed_alike(tg: &Path, bundle: &Path, notarized: bool) -> Result<(), Error> {
    let tg_team = team(tg)?;
    let bundle_team = team(bundle)?;
    if tg_team.is_none() || tg_team != bundle_team {
        return Err(Error::Runtime(format!(
            "signing team mismatch: tg is signed by {}, but the runtime is signed by {} — \
             rebuild the runtime with `cargo xtask runtime --identity ... --notary-profile ...` \
             using the same Developer ID",
            tg_team.as_deref().unwrap_or("none"),
            bundle_team.as_deref().unwrap_or("none (ad hoc)")
        )));
    }
    if !notarized {
        return Ok(());
    }
    Step::program(
        "validating stapled runtime ticket",
        "xcrun",
        ["stapler", "validate", text(bundle)?],
    )
    .quiet(bundle)
    .map_err(|_| {
        Error::Runtime(format!(
            "{} does not have a stapled notarization ticket; rebuild the runtime with \
             `cargo xtask runtime --identity ... --notary-profile ...`",
            bundle.display()
        ))
    })
}

fn team(code: &Path) -> Result<Option<String>, Error> {
    let step = Step::program(
        "inspecting code signature",
        "codesign",
        ["--display", "--verbose=2", text(code)?],
    );
    let output = step
        .command(workspace_root())
        .output()
        .map_err(|source| step.spawn_error(source))?;
    // `codesign --display` writes signature details to stderr.
    Ok(team_of(&String::from_utf8_lossy(&output.stderr)))
}

fn team_of(description: &str) -> Option<String> {
    description
        .lines()
        .find_map(|line| line.strip_prefix("TeamIdentifier="))
        .filter(|team| *team != "not set")
        .map(str::to_owned)
}

pub(super) fn zip(package: &Path, zip: &Path, unpacked: &Path, work: &Path) -> Result<(), Error> {
    Step::program(
        "packing zip archive",
        "ditto",
        [
            "-c",
            "-k",
            "--keepParent",
            "--norsrc",
            "--noextattr",
            "--noqtn",
            "--noacl",
            text(package)?,
            text(zip)?,
        ],
    )
    .run(work)?;
    Step::program(
        "unpacking zip archive for verification",
        "ditto",
        ["-x", "-k", text(zip)?, text(unpacked)?],
    )
    .run(work)
    .map(drop)
}

/// Applies a browser-style quarantine xattr so Gatekeeper validates `tg` and the runtime on
/// first launch.
pub(super) fn quarantine(directory: &Path, work: &Path) -> Result<(), Error> {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    Step::program(
        "applying browser quarantine attribute",
        "xattr",
        [
            "-r",
            "-w",
            "com.apple.quarantine",
            &format!("0083;{seconds:x};Safari;"),
            text(directory)?,
        ],
    )
    .run(work)
    .map(drop)
}

pub(super) fn await_gatekeeper(tg: &Path, work: &Path) -> Result<(), Error> {
    let step = Step::program(
        "waiting for Gatekeeper to accept notarized tg",
        "spctl",
        ["--assess", "--type", "install", "-vv", text(tg)?],
    );
    step.announce();
    let started = Instant::now();
    loop {
        let output = step
            .command(work)
            .output()
            .map_err(|source| step.spawn_error(source))?;
        // `spctl` prints its verdict to stderr and exits with code 3 when rejecting.
        let verdict = String::from_utf8_lossy(&output.stderr);
        let waiting = output.status.code() == Some(3)
            && verdict.contains("source=Unnotarized Developer ID")
            && started.elapsed() < TICKET_WAIT;
        if !waiting {
            eprint!("{verdict}");
            if !output.status.success() {
                return Err(step.failure(output.status));
            }
            eprintln!("accepted after {:.0} s", started.elapsed().as_secs_f64());
            return Ok(());
        }
        thread::sleep(Duration::from_secs(15));
    }
}

/// Renders the Homebrew cask by stripping the template header comment and substituting
/// `@VERSION@` and `@SHA256@`.
pub(super) fn cask_for(template: &str, version: &str, sha256: &str) -> Result<String, Error> {
    let cask = template
        .find("cask \"")
        .map(|start| &template[start..])
        .filter(|cask| cask.contains("@VERSION@") && cask.contains("@SHA256@"))
        .ok_or_else(|| {
            Error::Runtime(format!(
                "{CASK} must contain a cask block with @VERSION@ and @SHA256@ placeholders"
            ))
        })?;
    Ok(cask
        .replace("@VERSION@", version)
        .replace("@SHA256@", sha256))
}

#[cfg(test)]
mod tests {
    use super::super::COMPLETIONS;
    use super::*;
    use crate::files;

    #[test]
    fn the_cask_is_filled_in_from_its_template() {
        let template = files::read(&workspace_root().join(CASK)).unwrap();
        let digest = "0".repeat(64);
        let cask = cask_for(&template, "1.2.3", &digest).unwrap();
        assert!(cask.starts_with("cask \"tgk\" do\n"), "{cask}");
        assert!(cask.contains("  version \"1.2.3\"\n"), "{cask}");
        assert!(cask.contains(&format!("  sha256 \"{digest}\"\n")), "{cask}");
        assert!(!cask.contains('@'), "{cask}");
        for path in ["bin/tg"]
            .into_iter()
            .chain(COMPLETIONS.map(|(_, path)| path))
        {
            let installed = format!("\"tgk-#{{version}}-macos-arm64/{path}\"");
            assert!(cask.contains(&installed), "{installed} not in {cask}");
        }
        let kept = format!("/C/{}\"", runtime::BUNDLE_IDENTIFIER);
        assert!(cask.contains(&kept), "{kept} not in {cask}");
    }
}
