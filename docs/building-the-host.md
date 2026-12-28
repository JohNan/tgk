# Building the Ladybird host and runtime

tgk renders web pages, charts, and non-PNG images using [Ladybird](https://github.com/LadybirdBrowser/ladybird) inside a separate helper binary called `tgk-ladybird-host`. It's a small C++ program linked against Ladybird's libraries that speaks tgk's socket protocol and manages Ladybird's sandboxed sub-processes.

Because it links directly against Ladybird's internal libraries, the host must match the Ladybird revision pinned in `hosts/ladybird/LADYBIRD_REVISION`.

There are two ways to build it:

- **Developer build** — fast to iterate on while working on tgk locally. Nothing is packaged or installed.
- **Bundled runtime** — a self-contained bundle of Ladybird's helper processes, libraries, resources, and `tgk-ladybird-host`, built from a clean clone. This is what ships inside `tg` release packages.

Both require Ladybird's standard build prerequisites (on macOS: Xcode Command Line Tools, CMake, Ninja, and Python 3) plus roughly **16 GB of free disk space** and **~20 minutes** for the first build. On Linux, the build runs inside a Docker container with everything preinstalled.

## Developer build

```sh
cargo xtask ladybird   # clone and build the pinned Ladybird revision
cargo xtask host       # build tgk-ladybird-host against it
```

- `cargo xtask ladybird` clones the pinned commit into tgk's cache directory (`~/Library/Caches/tgk/ladybird` on macOS) and compiles it with Ladybird's release preset targeting baseline CPU instructions. Pass `--clean` to wipe and rebuild from scratch.
- `cargo xtask host` builds the C++ sources in `hosts/ladybird/src` using the same compiler and flags as Ladybird, and writes the binary to `target/ladybird-host`.
  - Already have your own Ladybird checkout? Point to it with `--ladybird DIR` or `LADYBIRD_SOURCE_DIR` (built via `Meta/ladybird.py build`). Pass `--any-revision` if your checkout isn't on the pinned commit.

To tell a source-built `tg` (or `cargo test`) where to find the host, export `TGK_LADYBIRD_HOST`:

```sh
export TGK_LADYBIRD_HOST="$PWD/target/ladybird-host/tgk-ladybird-host"
```

`cargo xtask ci` picks up your local build automatically, rebuilds the host, and runs the host-dependent tests.

## Building the standalone runtime

```sh
cargo xtask ladybird
cargo xtask runtime    # outputs to target/runtime
```

`cargo xtask runtime` always builds from tgk's own clean Ladybird clone so nothing from a local developer checkout leaks into user packages. It:

1. Copies Ladybird's helper binaries, libraries, and resources (skipping the desktop browser UI) and links `tgk-ladybird-host` against them.
2. On macOS, signs every binary — ad hoc by default, or with a Developer ID (`--identity`) and Apple notarization (`--notary-profile`).
3. Generates a file manifest and third-party license notices, and packs the runtime alongside the source tarballs for any LGPL libraries.
4. Verifies the packed runtime by unpacking it into a fresh directory, validating every file, and rendering the ECharts golden suite while checking that the processes don't load any stray files outside the runtime and OS libraries.

### Building for Linux (via Docker)

`cargo xtask linux` runs any xtask command inside an Ubuntu 24.04 container built from `packaging/linux/Dockerfile` (works with Docker or Colima):

```sh
cargo xtask linux ladybird
cargo xtask linux runtime   # outputs to target/linux-x86_64/runtime
```

Pass `--arch arm64` to build natively for 64-bit ARM on Apple silicon. Building `x86_64` on Apple silicon works via Rosetta (`colima start --vz-rosetta`), though the runtime smoke check only runs on native `x86_64` machines because Ladybird's syscall sandbox doesn't run under Rosetta.

## Building packages

`cargo xtask package` bundles `tg` together with the runtime built by `cargo xtask runtime`:

- **macOS:** produces a `.zip` archive (signed and notarized when given `--identity` and `--notary-profile`) and generates the Homebrew cask.
- **Linux:** run `cargo xtask linux package` to produce a `.tar.gz` archive and a `.deb` package.

Both verify the resulting archive by unpacking it cleanly and rendering a test chart. See [Releasing tgk](releasing.md) for the full release workflow.

## Updating the pinned Ladybird revision

Before bumping `hosts/ladybird/LADYBIRD_REVISION`, you can test against Ladybird's latest `master` commit:

```sh
cargo xtask ladybird-tip
```

This builds Ladybird's latest commit in a separate cache clone (`ladybird-tip`), compiles the host into `target/ladybird-host-tip`, and runs protocol checks so any upstream API breaks show up early.

When you're ready to update the pin:

1. Put the new commit SHA in `hosts/ladybird/LADYBIRD_REVISION`.
2. Run `cargo xtask ladybird && cargo xtask host`.
3. Run `cargo xtask ci` (and `cargo xtask golden` to see if any chart screenshots changed).
4. Push to `main` and check that the [Ladybird build for the next release](releasing.md#saved-ladybird-builds) succeeds.
