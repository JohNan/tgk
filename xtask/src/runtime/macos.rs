//! macOS runtime layout (`Ladybird.app`), Mach-O inspection, code signing, and notarization.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tgk_core::json::Json;

use super::{Conventions, Load, LoadCommands, Signing, binaries};
use crate::files::{self, text};
use crate::step::Step;
use crate::{Error, workspace_root};

pub(super) const CONVENTIONS: Conventions = Conventions {
    executables: "Ladybird.app/Contents/MacOS",
    libraries: "Ladybird.app/Contents/lib",
    host: "Ladybird.app/Contents/MacOS/tgk-ladybird-host",
    strip: &["-u", "-r"],
    system: &["/usr/lib/", "/System/"],
    tar_create: &[
        "--no-mac-metadata",
        "--no-xattrs",
        "--no-acls",
        "--no-fflags",
        "--uid",
        "0",
        "--gid",
        "0",
        "--numeric-owner",
        "-n",
        "-c",
    ],
};

const CONTENTS: &str = "Ladybird.app/Contents";

/// Browser UI files removed from `Ladybird.app/Contents/` (GUI app, `WebDriver`, Qt frameworks/plugins,
/// icons).
const INTERFACE: [&str; 7] = [
    "MacOS/ladybird",
    "MacOS/ladybird-driver",
    "Frameworks",
    "PlugIns",
    "Resources/qt.conf",
    "Resources/app_icon.icns",
    "Resources/Assets.car",
];

/// Distinct bundle ID under tgk's domain so per-app macOS state (such as GPU shader caches) stays
/// separate from a standalone Ladybird browser install.
pub(crate) const IDENTIFIER: &str = "dev.tgk.ladybird-runtime";

/// Entitlements kept from Ladybird's release entitlements (JIT for `LibJS`).
const GRANTED: [&str; 1] = ["com.apple.security.cs.allow-jit"];

/// Ladybird release entitlements intentionally withheld under the hardened runtime so pages can
/// never access camera or Bluetooth hardware.
const WITHHELD: [&str; 2] = [
    "com.apple.security.device.camera",
    "com.apple.security.device.bluetooth",
];

/// Required for ad-hoc signed hardened executables to load ad-hoc signed dylibs (which lack a
/// team ID for library validation).
const LIBRARY_VALIDATION: &str = "com.apple.security.cs.disable-library-validation";

const LIBRARY_COMMANDS: [&str; 6] = [
    "LC_ID_DYLIB",
    "LC_LOAD_DYLIB",
    "LC_LOAD_WEAK_DYLIB",
    "LC_REEXPORT_DYLIB",
    "LC_LOAD_UPWARD_DYLIB",
    "LC_LAZY_LOAD_DYLIB",
];

pub(super) fn assemble(installed: &Path, root: &Path) -> Result<(), Error> {
    let bundle = root.join("Ladybird.app");
    files::create_dir(root)?;
    files::rename(&installed.join("bundle/Ladybird.app"), &bundle)?;
    let contents = root.join(CONTENTS);
    // Ladybird's `UI/cmake/InstallRules.cmake` copies libraries into the bundle before installing
    // its own, so the latter end up in the sibling `lib/` directory instead.
    for entry in files::read_dir(&installed.join("lib"))? {
        let name = entry.file_name().unwrap_or_default();
        let target = contents.join("lib").join(name);
        if target.symlink_metadata().is_ok() {
            return Err(Error::Runtime(format!(
                "Ladybird installed {} both inside and alongside Ladybird.app",
                name.display()
            )));
        }
        files::rename(&entry, &target)?;
    }
    let info = contents.join("Info.plist");
    let minimum_system = Step::program(
        "reading minimum macOS version from Info.plist",
        "plutil",
        [
            "-extract",
            "LSMinimumSystemVersion",
            "raw",
            "-o",
            "-",
            text(&info)?,
        ],
    )
    .output(root)?;
    for part in INTERFACE {
        files::remove(&contents.join(part))?;
    }
    files::write(&info, info_plist(minimum_system.trim()))
}

/// Minimal background-only `Info.plist` with no document/URL handlers so macOS never surfaces
/// the runtime bundle as a launchable application.
fn info_plist(minimum_system: &str) -> String {
    let version = env!("CARGO_PKG_VERSION");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleExecutable</key>
	<string>tgk-ladybird-host</string>
	<key>CFBundleIdentifier</key>
	<string>{IDENTIFIER}</string>
	<key>CFBundleName</key>
	<string>tgk Ladybird runtime</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>{version}</string>
	<key>CFBundleVersion</key>
	<string>{version}</string>
	<key>LSBackgroundOnly</key>
	<true/>
	<key>LSMinimumSystemVersion</key>
	<string>{minimum_system}</string>
	<key>NSHighResolutionCapable</key>
	<true/>
</dict>
</plist>
"#
    )
}

pub(super) fn classify(name: &str) -> Load {
    if CONVENTIONS
        .system
        .iter()
        .any(|prefix| name.starts_with(prefix))
    {
        return Load::System;
    }
    let inside = ["@rpath/", "@loader_path/", "@executable_path/../lib/"]
        .iter()
        .find_map(|prefix| name.strip_prefix(prefix));
    match inside {
        Some(library) if !library.is_empty() && !library.contains('/') => {
            Load::Runtime(library.to_owned())
        }
        _ => Load::Elsewhere(name.to_owned()),
    }
}

fn parse(listing: &str) -> LoadCommands {
    let mut commands = LoadCommands::default();
    let mut command = "";
    for line in listing.lines().map(str::trim) {
        let value = |field: &str| {
            let value = line.strip_prefix(field)?;
            Some(value.split(" (offset ").next().unwrap_or(value).to_owned())
        };
        if let Some(name) = line.strip_prefix("cmd ") {
            command = name;
        } else if command == "LC_RPATH" {
            commands.rpaths.extend(value("path "));
        } else if command == "LC_BUILD_VERSION"
            && let Some(minimum) = value("minos ")
        {
            commands.minimum = Some(minimum);
        } else if LIBRARY_COMMANDS.contains(&command) {
            commands.libraries.extend(value("name "));
        }
    }
    commands
}

pub(super) fn load_commands(binary: &Path) -> Result<LoadCommands, Error> {
    let listing = Step::program(
        format!("inspecting Mach-O load commands of {}", binary.display()),
        "otool",
        ["-l", text(binary)?],
    )
    .output(workspace_root())?;
    Ok(parse(&listing))
}

/// Signs all runtime dylibs and executables (with hardened runtime and filtered entitlements),
/// then seals the outer `Ladybird.app` bundle when signing with a Developer ID.
pub(super) fn sign(
    root: &Path,
    entitlements: &Path,
    work: &Path,
    signing: &Signing,
) -> Result<(), Error> {
    let (executables, libraries) = binaries(root, &CONVENTIONS)?;
    let ad_hoc = *signing == Signing::AdHoc;
    eprintln!(
        "\n==> signing {} executables and {} libraries ({})",
        executables.len(),
        libraries.len(),
        match signing {
            Signing::AdHoc => "ad hoc".to_owned(),
            Signing::DeveloperId { identity, .. } => identity.clone(),
        }
    );
    let codesign = |title: &str, options: &[&str], paths: &[PathBuf]| -> Result<(), Error> {
        codesign_step(title, signing, options, paths)?.quiet(work)
    };
    codesign("signing runtime libraries", &[], &libraries)?;
    let plists = work.join("entitlements");
    files::create_dir(&plists)?;
    let plist = |executable: &str| plists.join(format!("{executable}.plist"));
    let prefix = format!("{IDENTIFIER}.");
    for executable in &executables {
        let name = executable.file_name().unwrap_or_default().to_string_lossy();
        let release = entitlements.join(format!("{name}.release.entitlements"));
        let mut granted = if release.is_file() {
            kept(&name, &granted_entitlements(&release)?)?
        } else {
            BTreeSet::new()
        };
        if ad_hoc {
            granted.insert(LIBRARY_VALIDATION.to_owned());
        }
        files::write(&plist(&name), entitlements_plist(&granted))?;
        eprintln!("{name}: {}", Vec::from_iter(granted).join(", "));
        codesign(
            &format!("signing {name}"),
            &[
                "--options",
                "runtime",
                "--prefix",
                &prefix,
                "--entitlements",
                text(&plist(&name))?,
            ],
            std::slice::from_ref(executable),
        )?;
    }
    let bundle = root.join("Ladybird.app");
    let mut verify = vec!["--verify", "--strict"];
    if ad_hoc {
        for binary in executables.iter().chain(&libraries) {
            verify.push(text(binary)?);
        }
    } else {
        // Signing the outer bundle seals all nested resources and applies the host's entitlements.
        let host = Path::new(CONVENTIONS.host)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        codesign(
            "signing Ladybird.app bundle",
            &[
                "--options",
                "runtime",
                "--entitlements",
                text(&plist(&host))?,
            ],
            std::slice::from_ref(&bundle),
        )?;
        verify.extend(["--deep", text(&bundle)?]);
    }
    Step::program("verifying code signatures", "codesign", verify).quiet(work)
}

pub(crate) fn codesign_step(
    title: &str,
    signing: &Signing,
    options: &[&str],
    paths: &[PathBuf],
) -> Result<Step, Error> {
    let mut args = vec!["--force", "--sign"];
    match signing {
        Signing::AdHoc => args.push("-"),
        Signing::DeveloperId { identity, .. } => args.extend([identity.as_str(), "--timestamp"]),
    }
    args.extend(options);
    for path in paths {
        args.push(text(path)?);
    }
    Ok(Step::program(title, "codesign", args))
}

pub(super) fn notarize_bundle(bundle: &Path, work: &Path, profile: &str) -> Result<(), Error> {
    notarize(bundle, profile, work)?;
    for step in staple_steps(bundle)? {
        step.run(work)?;
    }
    Ok(())
}

fn staple_steps(bundle: &Path) -> Result<[Step; 2], Error> {
    let bundle = text(bundle)?;
    Ok([
        Step::program(
            "stapling notarization ticket",
            "xcrun",
            ["stapler", "staple", bundle],
        ),
        Step::program(
            "validating stapled ticket",
            "xcrun",
            ["stapler", "validate", bundle],
        ),
    ])
}

/// Zips `code`, submits it to Apple's notary service, and waits for a verdict. On rejection,
/// fetches and prints Apple's submission log before returning an error.
pub(crate) fn notarize(code: &Path, profile: &str, work: &Path) -> Result<(), Error> {
    let file = work.join("notarization.zip");
    Step::program(
        "packing archive for notarization",
        "ditto",
        ["-c", "-k", "--keepParent", text(code)?, text(&file)?],
    )
    .run(work)?;
    let submit = submit_step(&file, profile)?;
    submit.announce();
    let printed = submit.output(work)?;
    let verdict = Json::parse(&printed).map_err(|error| {
        Error::Runtime(format!(
            "notarytool returned unexpected output ({error}): {printed:?}"
        ))
    })?;
    let field = |name| verdict.get(name).and_then(Json::as_str).unwrap_or_default();
    if field("status") == "Accepted" {
        eprintln!("notarized {} (submission {})", file.display(), field("id"));
        return Ok(());
    }
    if !field("id").is_empty() {
        let _ = Step::program(
            "fetching Apple notarization log",
            "xcrun",
            [
                "notarytool",
                "log",
                field("id"),
                "--keychain-profile",
                profile,
            ],
        )
        .run(work);
    }
    Err(Error::Runtime(format!(
        "Apple notarization failed for {}: {} ({})",
        file.display(),
        field("status"),
        field("message")
    )))
}

fn submit_step(file: &Path, profile: &str) -> Result<Step, Error> {
    Ok(Step::program(
        "submitting to Apple notary service",
        "xcrun",
        [
            "notarytool",
            "submit",
            text(file)?,
            "--keychain-profile",
            profile,
            "--wait",
            "--output-format",
            "json",
        ],
    ))
}

/// Filters Ladybird's release entitlements through `GRANTED` and `WITHHELD`, failing on any
/// newly added entitlement so it is reviewed explicitly.
fn kept(name: &str, release: &BTreeSet<String>) -> Result<BTreeSet<String>, Error> {
    let undecided: Vec<&str> = release
        .iter()
        .map(String::as_str)
        .filter(|entitlement| !GRANTED.contains(entitlement) && !WITHHELD.contains(entitlement))
        .collect();
    if !undecided.is_empty() {
        return Err(Error::Runtime(format!(
            "unreviewed Ladybird entitlement(s) on {name}: {} — add each to GRANTED or WITHHELD \
             in xtask/src/runtime/macos.rs",
            undecided.join(", ")
        )));
    }
    Ok(release
        .iter()
        .filter(|entitlement| GRANTED.contains(&entitlement.as_str()))
        .cloned()
        .collect())
}

fn granted_entitlements(path: &Path) -> Result<BTreeSet<String>, Error> {
    let json = Step::program(
        format!("reading entitlements from {}", path.display()),
        "plutil",
        ["-convert", "json", "-o", "-", text(path)?],
    )
    .output(workspace_root())?;
    let parsed = Json::parse(&json)
        .map_err(|error| Error::Runtime(format!("{}: {error}", path.display())))?;
    let members = parsed
        .as_object()
        .ok_or_else(|| Error::Runtime(format!("{} is not a plist dictionary", path.display())))?;
    Ok(members
        .iter()
        .filter(|(_, value)| value.as_bool() == Some(true))
        .map(|(key, _)| key.clone())
        .collect())
}

fn entitlements_plist(entitlements: &BTreeSet<String>) -> String {
    let mut plist = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST \
         1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist \
         version=\"1.0\">\n<dict>\n",
    );
    for entitlement in entitlements {
        let _ = write!(plist, "\t<key>{entitlement}</key>\n\t<true/>\n");
    }
    plist.push_str("</dict>\n</plist>\n");
    plist
}

/// Checks for thin or universal (32/64-bit) Mach-O magic bytes.
pub(super) fn is_mach_o(file: &Path) -> bool {
    use std::io::Read as _;
    let mut magic = [0; 4];
    File::open(file)
        .and_then(|mut file| file.read_exact(&mut magic))
        .is_ok_and(|()| {
            matches!(
                magic,
                [0xcf | 0xce, 0xfa, 0xed, 0xfe] | [0xca, 0xfe, 0xba, 0xbe | 0xbf]
            )
        })
}

pub(super) fn mapped_files(runtime: &Path) -> Vec<String> {
    let pattern = runtime.display().to_string();
    let pids = Command::new("pgrep")
        .args(["-f", &pattern])
        .stderr(Stdio::null())
        .output()
        .map_or_else(
            |_| String::new(),
            |output| String::from_utf8_lossy(&output.stdout).into_owned(),
        );
    let pids: Vec<&str> = pids.lines().collect();
    if pids.is_empty() {
        return Vec::new();
    }
    let Ok(mut lsof) = Command::new("lsof")
        .args([
            "-n",
            "-P",
            "-w",
            "-a",
            "-d",
            "txt",
            "-F",
            "n",
            "-p",
            &pids.join(","),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Vec::new();
    };
    let names = lsof.stdout.take().map_or_else(Vec::new, |stdout| {
        BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
            .filter_map(|line| line.strip_prefix('n').map(str::to_owned))
            .collect()
    });
    let _ = lsof.wait();
    names
}
