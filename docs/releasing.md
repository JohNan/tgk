# Releasing tgk

A release is triggered by pushing a signed `vX.Y.Z` tag. GitHub Actions builds the packages for each platform, verifies them, attaches build attestations, and creates a draft GitHub release containing:

| File | Description |
|---|---|
| `tgk-X.Y.Z-macos-arm64.zip` | macOS (Apple silicon): signed and notarized `tg` + Ladybird runtime (also used by Homebrew) |
| `tgk-X.Y.Z-linux-x86_64.tar.gz` | Linux x86-64 portable archive |
| `tgk_X.Y.Z-1_amd64.deb` | Debian & Ubuntu x86-64 package |
| `tgk-ladybird-runtime-…-sources.tar` | Source archives for the LGPL libraries bundled in each platform's runtime |
| `SHA256SUMS` | SHA-256 checksums for every release file |

## Cutting a release

1. Bump `version` in `Cargo.toml` and commit the change.
2. Create a signed tag and push it:

   ```sh
   git tag -s vX.Y.Z -m "tgk X.Y.Z"
   git push origin vX.Y.Z
   ```

3. Watch the [release workflow](../.github/workflows/release.yml) build, verify, and draft the release.
4. Review the draft release: download the assets, verify the checksums and attestations (see `SECURITY.md`), and test the macOS `.zip` downloaded through a browser so Gatekeeper verifies it.
5. Add release notes to the draft and publish it.
6. Copy the workflow's `homebrew-cask` artifact into `terminal-graphics/homebrew-tap` as `Casks/tgk.rb` and push.

## Building packages locally

You can run the same packaging tasks on your own machine to test changes before tagging (note that local builds won't have GitHub attestations).

### macOS

```sh
cargo xtask ladybird
cargo xtask runtime --identity IDENTITY --notary-profile PROFILE
cargo xtask package --identity IDENTITY --notary-profile PROFILE
```

- `IDENTITY` is your Developer ID Application certificate name or SHA-1 hash (`security find-identity -v -p codesigning`).
- `PROFILE` is a `notarytool` keychain profile created with `xcrun notarytool store-credentials PROFILE`.
- Omit both flags to sign ad hoc without notarizing — handy for local testing.

Outputs go to `target/package`.

### Linux (via Docker)

```sh
cargo xtask linux ladybird
cargo xtask linux runtime
cargo xtask linux package
```

Outputs go to `target/linux-x86_64/package`. On Apple silicon, `x86_64` builds work under Rosetta (`colima start --vz-rosetta`), though runtime smoke checks require a native `x86_64` host because Ladybird's syscall sandbox doesn't start under Rosetta. Pass `--arch arm64` to build and test natively on Apple silicon.

Note that local runtime builds may embed build-machine paths in a few third-party libraries; `cargo xtask runtime` prints any it finds. Clean CI builds don't have this issue.
