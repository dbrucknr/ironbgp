## 2026-12-10 (all crates: crates and programs renamed to ironbgp — ADR-081, stage 1)

The crates and programs are renamed from `pathvector` to `ironbgp`, the first of the
three stages in ADR-081. The old name belongs to an unrelated BGP project.

What an existing user must change:

- **Programs.** The daemon `pathvectord` is now `ironbgpd`; the CLI `pathvector` is now
  `ironbgp`; the tool binaries are `ironbgp-lab` and `ironbgp-mrt`. Scripts, service
  definitions and process monitors that name a binary (`ExecStart=`, `pgrep`, procmon's
  `--comm`) need the new name. Release archives are `ironbgpd-<tag>-<target>.tar.gz` and
  `ironbgp-<tag>-<target>.tar.gz`. The container image keeps its name
  (`ghcr.io/dbrucknr/pathvector`), but its entrypoint is now `ironbgpd`: a command that
  runs `pathvectord` inside it must run `ironbgpd`.
- **Cargo.** Package names are `ironbgp-*` (`cargo run -p ironbgpd`, `cargo run -p ironbgp`,
  `cargo test -p ironbgp-session`) and crate paths are `ironbgp_*` (`use ironbgp_types::…`).
  Directories moved to match: `crates/ironbgpd`, `crates/ironbgp`, `crates/ironbgp-*`,
  `tools/ironbgp-*`. The e2e image built from this repository is tagged
  `ironbgp-e2e:latest`, from `tools/ironbgp-e2e/Dockerfile.ironbgpd`; rebuild it before
  running a lab or the e2e tests.
- **Log targets.** Tracing targets follow the crate names, so `RUST_LOG` directives change:
  `pathvectord::session` is `ironbgpd::session`, `pathvectord::route` is
  `ironbgpd::route`, `pathvectord=info` is `ironbgpd=info` and `pathvector_session=debug`
  is `ironbgp_session=debug`. A directive with an old name now matches nothing. The
  default filter is `warn,ironbgpd::session=info,ironbgpd::route=info`.
- **Client library.** `pathvector-client` is now the `ironbgp-client` package, imported as
  `ironbgp_client`, and its client type is `IronbgpClient`; `PathvectorClient` remains as
  a deprecated alias. A project that depends on this repository by git must name the new
  package (`ironbgp-client = { git = … }`, or `package = "ironbgp-client"` to keep its
  own dependency key). `pathvector-client` 0.1.0 stays on crates.io; publishing
  `ironbgp-client` is a separate, manual step (`crates/ironbgp-client/RELEASING.md`).

Unchanged in this stage: metric names (`pathvectord_*`, `pathvector_session_*`), the gRPC
package `pathvector.v1`, configuration and state file names, environment variables
(`PATHVECTOR_*`, `PATHVECTORD_*`), the container image name and the Prometheus job names.
Stage 2 renames those and will say what to change.
