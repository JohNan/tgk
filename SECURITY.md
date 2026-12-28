# Security

## Reporting a vulnerability

Please report security issues privately rather than opening a public GitHub issue. You can use GitHub's [private vulnerability reporting](https://github.com/terminal-graphics/tgk/security/advisories/new) or email **security@tgk.dev**.

Once a fix is ready, we'll publish a security advisory and credit you (unless you prefer to stay anonymous).

Because tgk renders web content using [Ladybird](https://github.com/LadybirdBrowser/ladybird), vulnerabilities inside Ladybird itself should also be reported to the Ladybird team (see [their security policy](https://github.com/LadybirdBrowser/ladybird/blob/master/SECURITY.md)). Whenever Ladybird ships a security fix that affects the bundled runtime, we'll cut an updated tgk release.

## Verifying a download

Official release binaries are built from signed version tags via GitHub Actions, with macOS binaries signed and notarized by Apple. The bundled Ladybird may come from an earlier workflow run; releases only use Ladybird builds that this repository's workflows attested. Each release ships with `SHA256SUMS` and GitHub build attestations so you can verify any download:

```sh
shasum -a 256 --check --ignore-missing SHA256SUMS
gh attestation verify tgk-VERSION-macos-arm64.zip --repo terminal-graphics/tgk
```
