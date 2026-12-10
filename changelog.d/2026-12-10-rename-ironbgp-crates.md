## 2026-12-10 (all crates: crates and programs renamed to ironbgp — ADR-081, stage 1)

The crates and programs take the name `ironbgp`, the first of the three stages in
ADR-081. The previous name belongs to an unrelated BGP project.

What an existing user must change:

- **Programs.** The daemon is `ironbgpd`, the CLI `ironbgp`, and the tool binaries
  `ironbgp-lab` and `ironbgp-mrt`. Scripts, service definitions and process monitors
  that name a binary (`ExecStart=`, `pgrep`, procmon's `--comm`) need the new name.
  Release archives are `ironbgpd-<tag>-<target>.tar.gz` and
  `ironbgp-<tag>-<target>.tar.gz`. The container image's entrypoint is `ironbgpd`.
- **Cargo.** Package names are `ironbgp-*` (`cargo run -p ironbgpd`, `cargo run -p ironbgp`,
  `cargo test -p ironbgp-session`) and crate paths are `ironbgp_*` (`use ironbgp_types::…`).
  Directories moved to match: `crates/ironbgpd`, `crates/ironbgp`, `crates/ironbgp-*`,
  `tools/ironbgp-*`. The e2e image built from this repository is tagged
  `ironbgp-e2e:latest`, from `tools/ironbgp-e2e/Dockerfile.ironbgpd`; rebuild it before
  running a lab or the e2e tests.
- **Log targets.** Tracing targets follow the crate names, so `RUST_LOG` directives
  must name `ironbgpd::session`, `ironbgpd::route`, `ironbgpd` and `ironbgp_session`;
  a directive with an old name matches nothing. The default filter is
  `warn,ironbgpd::session=info,ironbgpd::route=info`.
- **Client library.** The client is the `ironbgp-client` package, imported as
  `ironbgp_client`, and its client type is `IronbgpClient`. A project that depends on
  this repository by git must name the new package (`ironbgp-client = { git = … }`, or
  `package = "ironbgp-client"` to keep its own dependency key). Publishing
  `ironbgp-client` is a separate, manual step (`crates/ironbgp-client/RELEASING.md`).

Unchanged in this stage: metric names, the gRPC package, configuration and state file
names, environment variables, the container image name and the Prometheus job names.
Stage 2 renames those.
