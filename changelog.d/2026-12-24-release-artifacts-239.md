## 2026-12-24 (publishing: provenance, SBOMs, checksums, vulnerability scans, pinned base images — part of issue #239, ADR-115)

Release files and the container image can now be checked. Each gets signed build provenance (GitHub artifact attestations, with no key to manage) and an SBOM, and a release gets `SHA256SUMS`. Commands: [deploy guide](docs/src/deploy/index.md#verifying-what-you-downloaded). None of it exists for anything published before this change.

- **The crates are now visible.** syft found 104 Debian packages and no Rust crates in the published image, so a scan said nothing about the daemon's dependencies. Release builds use `cargo auditable`, which embeds the crate list, and `.github/scripts/sbom.sh` fails if the list is missing.
- **Scanning.** grype stops a release on a High or Critical finding that has a fix. On `main` the same finding is a warning; the new weekly workflow `vulnerability-scan.yml` fails on it. Findings without a fix are listed and never fail. Pull requests are not scanned.
- **Order.** The image is pushed without a tag, scanned and attested, then tagged. The GitHub Release is created last and whole, by the only job that can write to the repository; before, four build jobs each could.
- **Pins.** `Dockerfile.ironbgpd`'s two base images and the `cross` image are pinned by digest, `cross`'s downloads by SHA-256, and the actions in the publishing workflows by commit. Dependabot (new) proposes updates. The published image also gets Debian's current fixes (`apt-get upgrade`).

`RELEASING.md` gave the image's version tags with a `v` (`:v0.1.0`); they are `:0.1.0` and `:0.1`, and a release also moves `:latest`.
