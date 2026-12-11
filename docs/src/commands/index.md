# Cheat sheet

The commands you reach for most, from the repository root. Each links to a
page with the variants and the reasons behind them. Every command here was
taken from the `Justfile`, `.github/workflows/ci.yml` or a binary's own
`--help`; see [About this book](../about.md) for how they were checked.

## Every day

| Command | What it does / when |
|---|---|
| `just ci` | Most of what CI's Test, Lint, MSRV and Docs jobs check, plus `lint-linux`. Not e2e, the kernel FIB tests, the fuzz lockfile check or the Book job. Run before pushing. Needs Docker (for `lint-linux`) and the 1.88 toolchain (for `msrv`) |
| `just test` | Workspace tests through nextest, then doctests. The fast inner loop |
| `cargo nextest run -p <crate> <substring>` | Only the tests of one crate whose name contains `<substring>` |
| `cargo nextest run -p <crate> -E 'test(<name>)'` | Tests matched by a nextest filterset |
| `cargo test --workspace --exclude ironbgp-e2e --doc` | Doctests (nextest cannot run them) |
| `cargo clippy --workspace --exclude ironbgp-e2e --all-targets -- -D warnings -A clippy::similar_names` | Clippy exactly as CI's Lint job runs it |
| `cargo fmt --check` | Formatting check, as CI runs it (`cargo fmt` fixes it) |
| `just e2e` | Build every test image, lint `ironbgp-e2e`, run the Docker suite |

## Before a pull request touches…

| You changed | Also run |
|---|---|
| `#[cfg(target_os = "linux")]` code, on macOS | `just lint-linux` |
| `tools/ironbgp-fuzz/Cargo.toml` or a dependency it uses | `cargo metadata --locked --format-version 1 --manifest-path tools/ironbgp-fuzz/Cargo.toml > /dev/null` |
| A decode path | `just fuzz-smoke` (nightly) |
| Daemon behaviour seen by peers | `just e2e`, or one e2e test against an image of your own ([e2e](e2e.md)) |
| Performance-sensitive code | `just equivalence <mrt> main`, then the relevant [harness](benchmarks.md) |
| Rustdoc | `just doc` |
| `Cargo.toml` or a lockfile | `just deny` ([licences, advisories](lint.md#supply-chain-and-api-compatibility)) |
| The public API of `ironbgp-client` or `ironbgp-credentials` | `just semver` |
| This book | `just docs-build` and `./scripts/check-docs.py` |

## Running things

| Command | What it does |
|---|---|
| `cargo build --release -p ironbgpd` | Release daemon at `target/release/ironbgpd` |
| `ironbgpd check config.toml` | Validate a configuration without starting anything (exit 0 = may start) |
| `RUST_LOG=info ./target/release/ironbgpd config.toml` | Run the daemon |
| `cargo run -p ironbgp -- peer list` | CLI against the default `http://127.0.0.1:50051` |
| `just dev` / `just ironbgp route list` / `just dashboard` | Local interop daemon (`config.toml`, gRPC on 50052) and the CLI pointed at it |
| `curl -s http://127.0.0.1:9180/readyz` | Readiness, when `health_port = 9180` |
| `curl -s http://127.0.0.1:9179/metrics` | Prometheus metrics, when `metrics_port = 9179` |

## Measuring

| Command | What it does |
|---|---|
| `cargo bench -p ironbgp-rib --bench select_best` | One criterion micro-benchmark |
| `just capacity --scales 3000000 --receivers 1 --extended-messages` | Origination capacity against BIRD receivers (Linux, Docker) |
| `just capacity --family ipv6 --daemons ironbgpd` | The same with IPv6 routes |
| `just headtohead ./latest-bview.gz` | Full-table workload against ironbgpd, BIRD, FRR and GoBGP |
| `just mrt ./latest-bview.gz 5` | Inbound full-table replay, median of 5 fresh daemons |

## Landing a change

| Command | What it does |
|---|---|
| `gh pr create --base main` | Open the pull request (add a `changelog.d/` fragment first) |
| `gh pr comment <pr> --body '@codex review'` | Ask Codex for a review (see [workflow](../workflow.md)) |
| `gh pr checks <pr> --watch` | Wait for CI |
| `gh pr merge <pr> --merge --match-head-commit <sha>` | Merge commit, only if the head is still the commit CI passed |
