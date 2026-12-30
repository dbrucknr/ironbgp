# Testing

> **You'll need to know:** how to build the workspace
> ([Starting the daemon](daemon.md)); [Docker](../topologies/index.md) for
> the end-to-end layer.

**In short.** Most tests run with `just test`, without Docker. The end-to-end
suite (`just e2e`) runs ironbgpd against real BGP daemons in containers.
Fuzzing, coverage, soak and the performance harnesses are separate commands.
How to choose which test to write, and what each layer proves, is
[TESTING.md](https://github.com/dbrucknr/ironbgp/blob/main/TESTING.md); the
testing rules (independent oracles, negative controls) are in
[ENGINEERING_PRINCIPLES.md](https://github.com/dbrucknr/ironbgp/blob/main/ENGINEERING_PRINCIPLES.md).

## The layers

| Layer | What it covers | Run with |
|---|---|---|
| Unit tests | Functions and edge cases, RFC-cited behaviour | `just test` |
| Doc tests | Every `# Examples` block, compiled and run | `just test` (its `--doc` step) |
| Property tests (proptest) | Invariants over many random inputs | `just test` |
| Snapshot tests | TUI render output against golden `.snap` files | `just test` |
| Dependency inversion | Every CLI subcommand against `MockDaemonClient`, no daemon | `just test` |
| Kernel FIB tests | Real rtnetlink and TCP MD5 in a network namespace (Linux, privileged) | [Build and test: kernel FIB tests](../commands/build-test.md#kernel-fib-tests) |
| Fuzz targets | Arbitrary bytes into the decoders, no panics | `just fuzz-smoke` |
| End-to-end | Sessions and routes against GoBGP, BIRD, FRR and mock peers in Docker | `just e2e` |
| Reference scenarios | The same events into ironbgpd, BIRD, FRR and GoBGP, each judged against the RFC text ([results](../gen/results/headtohead.md#reference-scenarios---mode-reference)). By hand, not in CI | `just headtohead-reference` |
| Soak | Seeded churn across several peers, judged by what the peers receive | `just soak` |

## Through the `just` recipes

| Recipe | Runs |
|---|---|
| `just test` | `cargo nextest run --workspace --exclude ironbgp-e2e`, then the doc tests |
| `just lint` | clippy as CI runs it |
| `just ci` | most of CI's Rust checks plus `lint-linux` (clippy in a Linux container); not the e2e suite, kernel FIB tests, fuzz or the book |
| `just e2e` | builds every test image, then the e2e suite with 8 test threads |
| `just fuzz-smoke` | each fuzz target for a short time (nightly toolchain) |
| `just soak` | the soak smoke preset, about 12 minutes |

Running one test, one file or a filter: [Build and test](../commands/build-test.md)
and [End-to-end tests](../commands/e2e.md).

## Soak

`soak` (in `ironbgp-loadtest`) runs one ironbgpd against simulated peers
and a simulated controller on loopback, applies a seeded synthetic workload
(the seed fixes the sequence of operations, not their timing), and checks each
observer peer's table, built from the UPDATEs it read off the wire, against
the workload's own model. Each known failing workload is kept as a fixture in
`tools/ironbgp-loadtest/fixtures/` that `--reproduce` re-runs alone. What it does
not yet cover (IPv6, Graceful Restart, route reflection and more) is listed in
its [README](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-loadtest/README.md#not-covered). Presets and flags:
[Churn and soak](../commands/benchmarks.md#churn-and-soak-soak). No
deployment-scale soak has been run yet
([#236](https://github.com/dbrucknr/ironbgp/issues/236),
[#286](https://github.com/dbrucknr/ironbgp/issues/286));
[How we test ironbgp under load](../performance/load-tests.md) says what it will
be and how it will be judged.

## Coverage

CI's `coverage` job runs on every pull request and push to `main`:

```bash
cargo llvm-cov --workspace --exclude ironbgp-e2e --exclude ironbgp-stress --exclude ironbgp-mrt --lcov --output-path lcov.info
```

and uploads `lcov.info` to [Codecov](https://codecov.io/gh/dbrucknr/ironbgp).
The repository's `codecov.yml` splits the report into two components, the
daemon and libraries (product) and the test tooling (harnesses, fuzz targets,
the MRT replayer), so tooling coverage stays visible without moving the
headline status. Patch coverage (the lines a pull request changes) is shown on
every pull request and never fails it. The README badge shows the product
component; the [components page](https://app.codecov.io/gh/dbrucknr/ironbgp/components)
shows both. A new crate must be added to exactly one of the two path lists in
`codecov.yml`; `scripts/check-codecov-paths.py` (`just check-codecov-paths`,
run in CI's test job) fails otherwise. Why:
[ADR-031](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-031--coverage-reports-the-product-and-the-test-tooling-separately).

Locally (`cargo install cargo-llvm-cov` once):

```bash
cargo llvm-cov --workspace                                   # summary table
cargo llvm-cov -p ironbgp-policy --show-missing-lines     # one crate's gaps
```

Line coverage says which code ran, not whether a test would notice it being
wrong. For that, break the code on purpose and show a test fails:
[Mutation checks](../commands/fuzz-coverage.md#mutation-checks).
