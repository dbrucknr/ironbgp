# Contributing to ironbgp

---

## Which crate do I edit?

Crates shipped in the released binaries live in `crates/`; test and development
tooling (end-to-end, fuzz, lab, load, soak, stress, MRT replay) lives in `tools/`. A
new crate goes in one of the two: `scripts/check-codecov-paths.py` fails CI for a
crate anywhere else (DECISIONS.md ADR-060).

| I want to add… | Edit these crates |
|---|---|
| A new path attribute (AS4_PATH, BGPsec, etc.) | `ironbgp-types` → `ironbgp-session` (codec) → `ironbgp-rib` (RIB storage) → `ironbgpd` (UPDATE handling) |
| A new gRPC RPC | `proto/ironbgp/v1/management.proto` → `crates/ironbgpd/src/grpc.rs` → classify it as read or write in `crates/ironbgpd/src/management/access.rs` → `crates/ironbgp-client/src/client_trait.rs` → `crates/ironbgp/src/` (CLI command) |
| A new policy condition or action | `crates/ironbgp-policy/src/` → update `ironbgpd` if the daemon needs to apply it |
| A new BGP message type or capability | `crates/ironbgp-session/src/codec/` |
| A new Linux kernel integration (FIB, syscall) | `crates/ironbgp-sys/src/` → `crates/ironbgpd/src/daemon.rs` |
| A new CLI subcommand | `crates/ironbgp/src/` (uses `DaemonClient` trait; add mock test in same file) |
| A new daemon config field | `crates/ironbgpd/src/config.rs` → `crates/ironbgpd/README.md` (document it) |

---

This document covers the local development workflow, CI requirements, and known
pain points. Read it before your first pull request.

Read [Engineering principles](ENGINEERING_PRINCIPLES.md) for the contracts and
evidence expected in implementation and review. Protocol changes must also
follow the RFC discipline in [AGENTS.md](AGENTS.md).

---

## Prerequisites

| Tool | macOS | Linux (Debian/Ubuntu) | Needed for |
|---|---|---|---|
| Rust (stable) | `rustup toolchain install stable` | same | everything; workspace MSRV is 1.88 |
| Rust 1.88 | `rustup toolchain install 1.88` | same | `just msrv` |
| protoc | `brew install protobuf` | `sudo apt install protobuf-compiler` | building: the gRPC proto files are compiled at build time |
| C toolchain | Xcode Command Line Tools | `sudo apt install build-essential` | building: some dependencies compile C code |
| just | `cargo install just` | same | the task runner; all recipes are in `Justfile` |
| cargo-nextest | `cargo install cargo-nextest --locked` | same | `just test`, `just msrv`, `just e2e` (see below) |
| jq | `brew install jq` | `sudo apt install jq` | `just check-test-bins`, part of `just ci` |
| Docker | [Docker Desktop](https://www.docker.com/products/docker-desktop/) | [Docker Engine](https://docs.docker.com/engine/install/), and add yourself to the `docker` group | `just e2e`, `just lint-linux`, the lab recipes |
| cargo-deny | `cargo install cargo-deny --version 0.22.3 --locked` | same | `just deny` (CI's Supply chain job) |
| cargo-semver-checks | `cargo install cargo-semver-checks --version 0.52.0 --locked` | same | `just semver` (CI's Semver job) |

### Linux setup in one go (Debian/Ubuntu)

```sh
sudo apt install build-essential protobuf-compiler jq
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh   # if rustup is missing
. "$HOME/.cargo/env"                 # puts cargo and rustup on this shell's PATH
rustup toolchain install stable 1.88
cargo install just
cargo install cargo-nextest --locked
# Docker Engine: https://docs.docker.com/engine/install/ , then
sudo usermod -aG docker "$USER"    # log out and back in afterwards
just test                          # confirms the build and the unit tests
```

### Optional tools

Install these only for the recipes that need them:

| Tool | Install | Needed for |
|---|---|---|
| Rust nightly and cargo-fuzz | `rustup toolchain install nightly` and `cargo install cargo-fuzz` | `just fuzz-build`, `just fuzz-smoke` and the other fuzz recipes |
| cargo-llvm-cov | `rustup component add llvm-tools-preview` and `cargo install cargo-llvm-cov --locked` | the coverage commands in [Fuzz and coverage](docs/src/commands/fuzz-coverage.md#coverage); CI's coverage job runs the same |
| cargo-mutants | `cargo install cargo-mutants --locked` | mutation checks: `cargo mutants --in-diff <diff>` or `cargo mutants -p <crate>`, to show which changes no test catches ([#617](https://github.com/dbrucknr/ironbgp/issues/617)) |
| containerlab | [install guide](https://containerlab.dev/install/); run as root or in the `clab_admins` group | the lab recipes (`just lab`, `just lab-judge` and others; see [lab/README.md](lab/README.md)) |
| Kani 0.68.0 | `cargo install --locked kani-verifier --version 0.68.0`, then `cargo kani setup` | `just kani` |
| mdbook 0.5.4 and mdbook-linkcheck2 0.13.0 | `cargo install mdbook --version 0.5.4 --locked` and `cargo install mdbook-linkcheck2 --version 0.13.0 --locked` | `just docs-build`, `just docs-serve` |
| An MRT table dump | `curl -O https://data.ris.ripe.net/rrc00/latest-bview.gz` | `just mrt ./latest-bview.gz`: replays a full table into ironbgpd ([docs](docs/src/commands/benchmarks.md)) |

The lab judges run their packet decoder (tshark) inside Docker, so it doesn't
need to be installed on the host.

---

## Local workflow

```sh
just ci          # Run everything CI runs (except e2e): tests, lint, fmt, docs, MSRV
just e2e         # Run the Docker-based end-to-end suite (requires Docker)
just lint-linux  # Run clippy inside a Linux/amd64 container (see below)
just deny        # After a dependency change: advisories, licences, sources (deny.toml)
just semver      # After a change to ironbgp-client's or ironbgp-credentials' public API
```

### What `just ci` runs

```
just check-test-bins   # cargo metadata + jq — no compilation, seconds
cargo nextest run --workspace --exclude ironbgp-e2e
cargo test --workspace --exclude ironbgp-e2e --doc
cargo clippy --workspace --exclude ironbgp-e2e --all-targets -- -D warnings
cargo fmt --check
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
CARGO_TARGET_DIR=target/msrv rustup run 1.88 cargo nextest run --workspace --exclude ironbgp-e2e
CARGO_TARGET_DIR=target/msrv rustup run 1.88 cargo test --workspace --exclude ironbgp-e2e --doc
```

This catches the vast majority of issues before pushing. Run it before every
commit.

**`just check-test-bins` runs first because it's cheap and catches a specific,
easy-to-reintroduce mistake:** any `[[bin]]` target (including auto-discovered
`src/bin/*.rs` files) that Cargo treats as testable by default but isn't
actually a test harness. See the Justfile recipe's own comment, or CHANGELOG.md
2026-07-04, for the exact failure mode this guards against — it previously
hung `cargo nextest run` indefinitely with no error output.

**GitHub Actions uses `mold` as the linker; local dev doesn't.** The `Test`/
`Lint`/`MSRV` jobs and the e2e job's three Rust-compiling Docker images
(`ironbgpd`, `mock_rtr_server`, `mock_bgp_peer`) set `RUSTFLAGS=-C
link-arg=-fuse-ld=mold` and install `mold` via apt — Linux-only, and only
inside CI/those Dockerfiles. There's no committed `.cargo/config.toml`, so
this has zero effect on `just ci` or any other local build regardless of
platform. If CI's build/link timing looks meaningfully different from your
own `just ci` run, this is why — see CHANGELOG.md 2026-07-04 for the measured
numbers.

**`just msrv` uses a separate `target/msrv` directory**, not the same
`target/debug` that `just test` uses. Cargo's build fingerprints include the
exact rustc version, so alternating between the stable toolchain and 1.88
against one shared target directory forces a full workspace rebuild (all
~150+ dependencies) on every single switch — measured at ~19 minutes locally.
A separate target dir per toolchain avoids that entirely: the first `just
msrv` run is still a full cold build, but every run after that is
incremental and takes single-digit seconds, matching `just test`. This costs
extra disk space (`target/msrv` is a full second copy of the dependency
build artifacts) but is worth it if you run `just msrv` more than once.

---

## Why cargo-nextest

`just test`, `just msrv`, and `just e2e` run tests through
[cargo-nextest](https://nexte.st/) instead of the built-in `cargo test`
harness. nextest runs each test in its own process, which schedules across
CPU cores far more aggressively than `cargo test`'s in-binary thread pool —
on this workspace's ~1,100 unit/integration tests it's the difference between
several minutes and a few seconds of actual test-execution time. CI uses it
too (`.github/workflows/ci.yml`), so a slow local `cargo test` habit will look
noticeably slower than CI.

**Install once:** `cargo install cargo-nextest --locked`. Without it, `just
test`/`just msrv`/`just e2e` fail immediately with "no such subcommand:
`nextest`".

**Doctests still run separately.** nextest does not execute doctests at all
(no flag enables it — this is a known, permanent nextest limitation, not a
config gap). Every recipe that used to run `cargo test` (which implicitly
included doctests) now runs `cargo nextest run` followed by a second
`cargo test --workspace ... --doc` step. Doctests are kept because they're
real, compiled, runnable examples in doc comments — the fast-but-incomplete
option would be dropping them, and we're not doing that.

**`just e2e` runs at `--test-threads 8` locally**, higher than CI's `4`,
because each e2e test already allocates its own isolated Docker bridge
network and host ports (see `tools/ironbgp-e2e/src/lib.rs`), so concurrent runs
are safe by construction — the number is a hardware-appropriate guess, not a
correctness requirement. Lower it if Docker Desktop's resource limits make
local e2e runs flaky.

---

## The macOS / Linux clippy split

**The most common source of CI failures when developing on macOS.**

The workspace enables `clippy::all` and `clippy::pedantic` as errors. Any code
inside a `#[cfg(target_os = "linux")]` block is **never compiled on macOS**, so
clippy never sees it locally. On `ubuntu-latest` in GitHub Actions, that code
compiles and any lint violations become CI failures.

### When this bites you

Any time you touch:
- `crates/ironbgp-sys/src/tcp/linux.rs` and `crates/ironbgp-sys/tests/tcp_md5_loopback.rs` — the Linux `TCP_MD5SIG` adapter and its live tests
- `crates/ironbgp-sys/src/fib/linux.rs` — the netlink FIB backend
- Any new `#[cfg(target_os = "linux")]` code you add

### How to catch it before pushing

```sh
just lint-linux
```

This runs `cargo clippy --workspace --exclude ironbgp-e2e --all-targets -- -D warnings` inside a
`rust:1.88-slim` (the MSRV) Docker container pinned to `linux/amd64`. CI lints
with a newer pinned toolchain, so code must pass both. `ironbgp-e2e` is excluded here for the same reason it's excluded
from `just test`/`just msrv`: it pulls in `testcontainers`, a heavy
compile-time dependency, for no benefit in this recipe. It's still linted —
`just e2e` runs `cargo clippy -p ironbgp-e2e` before the test suite,
where the Docker/compile cost is already being paid.

**First run is slow.** On an M2 Mac, the initial compile takes 15–30 minutes:
- Docker pulls the `linux/amd64` image (once)
- Every crate compiles from scratch under Rosetta 2 x86 emulation (once)

Subsequent runs are fast because two Docker volumes persist between container
invocations: `ironbgp-linux-cargo` holds the crate registry (shared by every
checkout), and `ironbgp-linux-target-<hash>` holds the build output. The
`<hash>` is the SHA-256 of the checkout's absolute path, so each clone or
worktree gets its own target volume and parallel worktrees never reuse or
overwrite each other's builds. A new worktree's first run is therefore a cold
build. List the volumes with `docker volume ls --filter
name=ironbgp-linux-target-` and remove the ones for worktrees you deleted.

**Rule of thumb:** run `just lint-linux` whenever you touch Linux-gated code.
For all other changes, `just ci` is sufficient.

### The other direction: Linux-only code without a gate

On Linux the reverse happens: a Linux-only item used without a `cfg` gate,
such as `getrusage(UsageWho::RUSAGE_THREAD)` (issue #519), compiles, and then
the macOS build fails. A test helper used only by Linux-gated tests is dead
code on macOS, which `-D warnings` rejects. CI's "macOS type-check" job
catches both. To run it locally from Linux:

```sh
rustup target add aarch64-apple-darwin
just check-macos
```

It type-checks every crate's tests and links nothing; `scripts/check-macos-tests.sh`
explains how it gets past the C dependencies. Gate the code with
`#[cfg(target_os = "linux")]` and give other platforms a fallback, as
`lock_timing::trace` does for its per-thread counters.

### Common Linux-only lint violations

These are the ones that have bitten us. All are in pedantic and invisible on macOS:

| Lint | Trigger | Fix |
|---|---|---|
| `doc_markdown` | Function name in doc comment without backticks | `` `install_tcp_md5_key` `` not `install_tcp_md5_key` |
| `struct_field_names` | All fields share a common prefix (e.g. `tcpm_`) | `#[allow(clippy::struct_field_names)]` with a comment explaining why (kernel ABI) |
| `cast_possible_truncation` | `i32 as u16`, `usize as u8`, `usize as u32` in FFI | `#[allow(...)]` with a comment proving the value fits, or `try_from().expect()` |
| `unnested_or_patterns` | `Some(A) \| Some(B)` in `matches!` | `Some(A \| B)` |
| `items_after_statements` | `use` or `struct` defined after a `let` in a function body | Move items to the top of the block |

---

## End-to-end tests

The e2e suite runs `ironbgpd` and its peers (GoBGP, BIRD, FRR and mock peers) as Docker containers. See
[TESTING.md](TESTING.md) for full details.

```sh
just e2e          # Build the images and run all the e2e tests
just e2e-images   # Build images only (skips tests)
```

**After changing `ironbgpd` source, always rebuild the image before running
e2e tests.** `just e2e` does this automatically. Running `cargo test -p
ironbgp-e2e` directly against a stale image is the most common source of
confusing e2e failures — the old binary silently ignores new TOML fields added
with `#[serde(default)]`.

**If a test topology has ironbgpd re-advertise a route between two GoBGP
(or BIRD/FRR) peers, give them distinct ASes.** Reusing one peer's AS for
another looks harmless — ironbgpd only cares about peer IP, not AS — but
the *receiving* peer runs its own independent BGP implementation with its own
AS_PATH loop-prevention (RFC 4271 §9.1.2): once ironbgpd prepends its own
AS and re-advertises, the AS_PATH already contains the originating peer's AS.
If the receiving peer happens to share that same AS, it silently discards the
route as a routing loop. This looks exactly like an export-policy bug from
ironbgpd's side (the route is correctly queued and sent) and cost real
debugging time in `GrIpv6ObserverHarness`
(`tools/ironbgp-e2e/src/lib.rs`) before the cause was found — give every peer in
a multi-peer topology its own AS unless the test specifically needs to share
one.

---

## Test layers

See [TESTING.md](TESTING.md) for the full testing philosophy and coverage map.
Quick reference:

| Command | What it runs |
|---|---|
| `cargo test` | Unit + doc + prop tests across all crates |
| `just fuzz-smoke` | 60 s fuzz smoke run (requires nightly) |
| `just e2e` | Full Docker e2e suite |
| `just lint-linux` | Linux clippy (catches macOS blind spots) |

---

## Changelog entries

Don't edit `CHANGELOG.md` in a pull request. Add a file under `changelog.d/`
instead — see [changelog.d/README.md](changelog.d/README.md).

A pull request only needs syncing with `main` when GitHub reports a conflict:
`main` doesn't require branches to be up to date, and every push re-runs CI.

---

## Commit style

- Present-tense imperative subject line: `fix: collapse nested if in grpc test`
- Prefix: `fix:`, `feat:`, `chore:`, `docs:`, `test:`, `refactor:`
- Body explains *why*, not *what* — the diff already shows what changed
- Reference the RFC when fixing a protocol bug: `fix: enforce RFC 8212 default-reject on eBGP`

---

## Adding Linux-gated code

If you add a new `#[cfg(target_os = "linux")]` block:

1. Write it, run `just ci` to confirm it compiles on macOS.
2. Run `just lint-linux` before pushing to confirm clippy is clean on Linux.
3. Add a `#[cfg(not(target_os = "linux"))]` stub or `let _ = ...` for any
   variables that would otherwise be unused on non-Linux platforms.
4. Add a comment explaining what the Linux path does and why the non-Linux
   path is a no-op (or why the feature is Linux-only).
