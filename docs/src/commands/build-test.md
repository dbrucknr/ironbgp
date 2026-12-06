# Build and test

Tool setup (Rust, the 1.88 toolchain, `protoc`, `just`, `cargo-nextest`,
Docker, `jq`) is listed in
[CONTRIBUTING.md, Prerequisites](https://github.com/dbrucknr/pathvector/blob/main/CONTRIBUTING.md#prerequisites).
The testing philosophy, the seven test layers, and which kind of test to write
are in [TESTING.md](https://github.com/dbrucknr/pathvector/blob/main/TESTING.md).

## Build

| Command | What it does / when |
|---|---|
| `cargo build --workspace` | Debug build of every crate |
| `cargo build -p pathvectord -p pathvector` | Just the daemon and the CLI |
| `cargo build --release -p pathvectord` | Release daemon; use it for anything you will measure |
| `cargo build --profile profiling -p pathvectord` | Release code with line tables, so `samply` or `perf` can name inlined functions |
| `cargo build --release -p pathvectord --features dhat-heap` | Heap profiling build: writes `dhat-heap.json` on SIGINT/SIGTERM. Much slower; never for production |

## Tests

nextest runs each test in its own process and does not run doctests, so every
full run is two commands. Why nextest, and why doctests are kept, is in
[CONTRIBUTING.md, Why cargo-nextest](https://github.com/dbrucknr/pathvector/blob/main/CONTRIBUTING.md#why-cargo-nextest).

| Command | What it does / when |
|---|---|
| `just test` | The two commands below, in order |
| `cargo nextest run --workspace --exclude pathvector-e2e` | Every unit, integration and property test, as CI's Test job runs it. `pathvector-e2e` needs Docker images and has [its own page](e2e.md) |
| `cargo test --workspace --exclude pathvector-e2e --doc` | Doctests, as CI runs them |
| `cargo nextest run -p pathvector-rib` | One crate |
| `cargo nextest run -p pathvector-policy prefix` | Tests in one crate whose name contains `prefix` |
| `cargo nextest run -p pathvector-types -E 'test(prop_)'` | A nextest filterset; `cargo nextest help filterset` has the syntax |
| `cargo nextest run -p pathvectord --test restart` | One integration-test file (`crates/pathvectord/tests/restart.rs`) |
| `cargo nextest list -p <crate>` | List test names without running them |
| `NEXTEST_RETRIES=0 cargo nextest run ... --no-fail-fast` | No retries, and run everything even after a failure. Retries are already 0 except for `pathvector-e2e` (`.config/nextest.toml`) |
| `cargo test -p pathvector-policy --doc` | One crate's doctests |
| `./scripts/check-test-bins.sh` (`just check-test-bins`) | Seconds, no compilation: fails if a `[[bin]]` target would be run as a test harness and hang nextest. CI's first test step |

## MSRV

| Command | What it does / when |
|---|---|
| `just msrv` | Tests and doctests on Rust 1.88, in `target/msrv` so switching toolchains does not rebuild everything. Mirrors CI's MSRV job |

## Kernel FIB tests

CI runs the live-kernel FIB tests as root inside a throwaway network
namespace, never in the host's own. Only the test binary runs under `sudo`:

```sh
bin=$(cargo test -p pathvector-sys --test kernel_fib_netns --no-run --message-format=json \
  | jq -r 'select(.target.name == "kernel_fib_netns" and .executable != null) | .executable')
sudo unshare --net -- "$bin" --ignored
```

## Changelog

| Command | What it does / when |
|---|---|
| `./scripts/collect-changelog.sh` | Moves every `changelog.d/` fragment into `CHANGELOG.md`, newest first, and deletes the fragments. Before a release, committed on its own; never in a feature PR |
