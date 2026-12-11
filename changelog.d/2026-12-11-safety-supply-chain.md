## 2026-12-11 (CI, ironbgp-sys: cargo-deny, cargo-semver-checks, `forbid(unsafe_code)` in every crate root — ADR-085)

CI gains two jobs. **Supply chain** runs `cargo deny check` with the new `deny.toml`
against the workspace and the fuzz crate's lockfile: RustSec advisories (vulnerable,
unsound, yanked, unmaintained), a licence allow-list taken from today's tree, crates.io as
the only source, and duplicate versions as warnings. **Semver** runs `cargo semver-checks`
on `ironbgp-client` and `ironbgp-credentials` against their latest crates.io versions on
every pull request; a break fails unless the pull request bumps the crate to a breaking
version. Both tools are pinned prebuilt binaries; `just deny` and `just semver` run them
locally.

The first run found, and this change fixes by updating the lockfiles: `h2` 0.4.14
(RUSTSEC-2026-0258, unbounded empty DATA frames, reachable through the gRPC server) →
0.4.21; `tokio` 1.52.3 (RUSTSEC-2026-0386, unsound `AsyncFd::new`) → 1.54.1;
`crossbeam-epoch` (RUSTSEC-2026-0204) → 0.9.21; `serde_json` (RUSTSEC-2026-0649, -0650,
-0659) → 1.0.157; `url` (RUSTSEC-2026-0592, e2e harness only) → 2.5.9; `pulldown-cmark`
(RUSTSEC-2026-0414, -0433, build-time only) → 0.13.6; and the yanked `pin-project-lite`
0.2.17 and, in the fuzz lockfile, `serde` 1.0.229. Two "unmaintained" notices with no
fixed release are ignored with their reasons in `deny.toml`: `paste` and
`astral-tokio-tar`.

Every crate root, binary, example, bench, fuzz target and build script outside
`ironbgp-sys` now starts with `#![forbid(unsafe_code)]`, so a manifest edit cannot let
`unsafe` in. `ironbgp-sys` denies `unsafe_op_in_unsafe_fn` and
`clippy::undocumented_unsafe_blocks`, and asserts at compile time the length it passes
with `TCP_MD5SIG`, the `sockaddr_in` it copies into it, and the 4-byte `int` that
`IP_MINTTL`, `IPV6_MINHOPCOUNT` and `SIOCOUTQ` use. `ARCHITECTURE.md` said no crate could
opt out of the workspace's `unsafe_code = "forbid"`; `ironbgp-sys` does, and now says so.
