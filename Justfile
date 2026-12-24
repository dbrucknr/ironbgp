# ironbgp task runner — install just with `cargo install just`
# Usage: just <recipe>   |   just --list

# cargo-fuzz hardcodes Command::new("cargo") — it never reads the CARGO env
# var. The only reliable fix is to put the nightly bin dir first in PATH so
# that "cargo" resolves to nightly before Homebrew's stable binary.
#
# `rustup which` is the platform-independent way to locate the real nightly
# binary regardless of what `cargo` points to in PATH. just evaluates both
# variables for every recipe, so neither may fail, or print, on a machine
# without them: `just demo` needs no Rust at all.
nightly-bin    := `rustup which --toolchain nightly cargo 2>/dev/null | sed 's|/cargo$||'`
cargo-fuzz-bin := `which cargo-fuzz 2>/dev/null || echo cargo-fuzz`

# Show available recipes
default:
    @just --list

# ── Demo ─────────────────────────────────────────────────────────────────────

# Show ironbgp blocking traffic on a real router. Needs Docker and containerlab.
# Uses the published image; `just demo --build` builds this checkout instead.
demo *args:
    @./scripts/demo.sh {{args}}

# Remove everything `just demo` started.
demo-down:
    @./scripts/demo.sh down

# ── Local interop (GoBGP + ironbgpd, no Docker) ────────────────────────────

# Start GoBGP for local interop testing (non-privileged ports).
# Reads gobgp.toml from the workspace root. GoBGP uses 127.0.0.2, which macOS
# needs added first: sudo ifconfig lo0 alias 127.0.0.2 up
gobgp-up:
    gobgpd -f gobgp.toml

# Start ironbgpd against the local interop config (config.toml).
dev:
    RUST_LOG=ironbgpd=debug,ironbgp_session=debug cargo run -p ironbgpd -- config.toml

# Open the live TUI dashboard pointed at the local dev daemon.
dashboard:
    cargo run -p ironbgp -- --address http://127.0.0.1:50052 dashboard

# Run any ironbgp CLI command against the local dev daemon.
# Usage: just ironbgp route list   |   just ironbgp peer list   |   just ironbgp watch routes
ironbgp *args:
    cargo run -q -p ironbgp -- --address http://127.0.0.1:50052 {{args}}

# Run the simulated BGP exchange (gobgp-up + dev must already be running).
exchange:
    ./scripts/exchange.sh

# ── Standard suite ────────────────────────────────────────────────────────────

# CI also runs e2e (`just e2e`, Docker), the fuzz smoke run and coverage;
# those are not here.
# Run the checks CI's Test, Lint, Docs and MSRV jobs run
ci: check-test-bins check-codecov-paths test lint lint-e2e lint-linux fmt-check fuzz-lockfile doc msrv

# `ironbgp-fuzz` has its own Cargo.lock; a dependency change elsewhere in
# the workspace can leave it stale, which only this check notices.
# CI's "Fuzz lockfile is current" step
fuzz-lockfile:
    cargo metadata --locked --format-version 1 --manifest-path tools/ironbgp-fuzz/Cargo.toml > /dev/null

# Needs cargo-deny 0.22.3 (`cargo install cargo-deny --version 0.22.3 --locked`).
# Policy in deny.toml; DECISIONS.md ADR-085.
# CI's Supply chain job: advisories, licences, sources, duplicates
deny:
    cargo deny --locked check
    cargo deny --locked --manifest-path tools/ironbgp-fuzz/Cargo.toml check

# Needs cargo-semver-checks 0.52.0 and network access to crates.io.
# CI's Semver job: published crates against their latest crates.io versions
semver:
    cargo semver-checks -p ironbgp-client -p ironbgp-credentials

# Part of CI's End-to-end job. Compiles the e2e crate without running it, so
# it needs no Docker.
# CI's "Lint ironbgp-e2e" step
lint-e2e:
    cargo clippy -p ironbgp-e2e --all-targets -- -D warnings

# Flushes out timing-dependent tests before they reach CI: the flakes found
# so far only showed under load or on slow runners.
# Example: `just stress-tests 'test(/listing_tests/)' 30 load`.
# Run matching tests many times, optionally with every core kept busy
stress-tests filter count='50' load='':
    #!/usr/bin/env bash
    set -euo pipefail
    # Build first: compiling with every core busy takes far longer.
    cargo nextest run --workspace --exclude ironbgp-e2e --no-run
    pids=()
    if [ -n "{{load}}" ]; then
        # nproc is GNU coreutils (Linux); macOS has sysctl. Refuse rather than
        # silently run without load.
        cpus=$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || true)
        if ! [[ "$cpus" =~ ^[1-9][0-9]*$ ]]; then
            echo "stress-tests: cannot count CPUs for the load option" >&2
            exit 1
        fi
        echo "load: $cpus busy loops"
        for _ in $(seq "$cpus"); do (while :; do :; done) & pids+=($!); done
        trap 'kill "${pids[@]}" 2>/dev/null || true' EXIT
    fi
    uptime
    cargo nextest run --workspace --exclude ironbgp-e2e --no-fail-fast \
        -E '{{filter}}' --stress-count {{count}}
    uptime

# Guards against a `[[bin]]` (including auto-discovered src/bin/*.rs targets)
# that Cargo will treat as testable (the `test` field defaults to `true`) but
# isn't a real test harness. Without an explicit `test = false`, `cargo test`/
# `cargo nextest run` invoke the compiled binary with `--list --format terse`
# during discovery; if the binary's real `main` doesn't understand that flag
# and does real work unconditionally (spawns a server, connects somewhere,
# runs a workload), the whole test run hangs indefinitely with no error
# output. This bit `ironbgp-stress`'s `stress` binary and
# `ironbgp-e2e`'s `mock_rtr_server`/`mock_bgp_peer` (see CHANGELOG.md
# 2026-07-04) before `test = false` was added to each. Runs in seconds —
# purely `cargo metadata` + a grep, no compilation.
#
# Lives in scripts/ rather than inline so CI can call it directly with plain
# bash, without installing just.
check-test-bins:
    ./scripts/check-test-bins.sh

# Every workspace crate is in exactly one codecov.yml path list: under
# crates/ (shipped) or tools/ (tooling)
check-codecov-paths:
    ./scripts/check-codecov-paths.py

# nextest runs each test in its own process for much better parallelism than
# the built-in harness, but it does not support doctests, so those still run
# as a second, separate step. Requires cargo-nextest — see CONTRIBUTING.md.
# Run the full test suite (excludes ironbgp-e2e, which requires Docker images)
test:
    cargo nextest run --workspace --exclude ironbgp-e2e
    cargo test --workspace --exclude ironbgp-e2e --doc

# Uses a separate target dir (target/msrv) so this never shares build
# artifacts with `just test`'s stable-toolchain target/debug — cargo's
# fingerprints include the exact rustc version, so alternating toolchains
# against one shared target dir forces a full workspace rebuild (all ~150+
# dependencies) on every switch. Costs extra disk space; the first run into
# target/msrv is still a full cold build, but every run after that is
# incremental, matching `just test`'s speed instead of always paying ~19 min.
# Test against the minimum supported Rust version (mirrors the msrv CI job)
msrv:
    CARGO_TARGET_DIR=target/msrv rustup run 1.88 cargo nextest run --workspace --exclude ironbgp-e2e
    CARGO_TARGET_DIR=target/msrv rustup run 1.88 cargo test --workspace --exclude ironbgp-e2e --doc

# Configure git to use the committed hooks in .githooks/.
# Run once after cloning: just install-hooks
install-hooks:
    git config core.hooksPath .githooks
    @echo "Hooks installed. The pre-push hook will run 'just e2e' before each push."
    @echo "Skip with: git push --no-verify"

# Clippy across all targets (warnings promoted to errors, matching CI)
# ironbgp-e2e is excluded here (matching test/msrv) since it pulls in
# testcontainers, a heavy compile-time dependency, for no benefit -- e2e code
# still gets linted, just as part of `just e2e` below where the Docker/compile
# cost is already being paid.
lint:
    cargo clippy --workspace --exclude ironbgp-e2e --all-targets -- -D warnings -A clippy::similar_names

# Run clippy inside a Linux container — catches #[cfg(target_os = "linux")]
# warnings invisible on macOS. Requires Docker.
#
# Two named volumes are kept across runs:
#   ironbgp-linux-cargo         — crate registry (downloaded once, shared;
#                                 Cargo locks it, so concurrent runs are safe)
#   ironbgp-linux-target-<hash> — compiled artifacts (incremental builds,
#                                 Linux FS), one per checkout
#
# The target volume is keyed by a SHA-256 of this checkout's absolute path.
# Every checkout is mounted at the same /workspace, so a shared target volume
# would let parallel worktrees reuse or clobber each other's builds. Each
# worktree's first run is therefore a cold build. `docker volume ls --filter
# name=ironbgp-linux-target-` lists them; remove ones you no longer need.
#
# Source is mounted read-only; CARGO_TARGET_DIR redirects build output to the
# named volume, keeping Docker Desktop's slow macOS-FS I/O out of the hot path.
#
# First run: ~5–10 min (image pull + compile all deps).
# Subsequent runs: ~30 s (incremental, cache warm).
lint-linux:
    docker run --rm \
        --platform linux/amd64 \
        -v "{{justfile_directory()}}:/workspace:ro" \
        -v ironbgp-linux-cargo:/usr/local/cargo/registry \
        -v "ironbgp-linux-target-{{sha256(justfile_directory())}}:/target" \
        -w /workspace \
        -e CARGO_TARGET_DIR=/target \
        rust:1.88-slim \
        sh -c "apt-get update -qq && apt-get install -y -qq protobuf-compiler make >/dev/null \
            && rustup component add clippy 2>/dev/null \
            && cargo clippy --workspace --exclude ironbgp-e2e --all-targets -- -D warnings \
                -A clippy::similar_names"

# Type-check every crate's tests for macOS from Linux, warnings denied: the
# other direction of lint-linux. CI's "macOS type-check" job (issue #519).
# Needs `rustup target add aarch64-apple-darwin`; links nothing.
check-macos target="aarch64-apple-darwin":
    RUSTFLAGS="-D warnings" scripts/check-macos-tests.sh {{target}}

# Verify rustfmt formatting (does not modify files)
fmt-check:
    cargo fmt --check

# Build documentation and fail on any warning
doc:
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps

# Build the maintainer handbook (docs/, output in docs/book/) and check its links.
# Needs `cargo install mdbook --version 0.5.4 --locked`; also install
# mdbook-linkcheck2 0.13.0 to check links between pages, as CI does.
docs-build:
    ./scripts/gen-docs.py
    mdbook build docs
    ./scripts/check-docs.py

# Serve the handbook with live reload at http://localhost:3000
docs-serve:
    ./scripts/gen-docs.py
    mdbook serve docs --open

# ── End-to-end ────────────────────────────────────────────────────────────────

# GoBGP version embedded in the gobgpd Docker image.
gobgp-version := "4.12.0"

# Tag for every e2e image. The harness reads the same variable
# (tools/ironbgp-e2e/src/images.rs), so `IRONBGP_E2E_IMAGE_TAG=lane-x just
# e2e-images` builds images that a test run with the same variable uses, and
# parallel runs on one Docker host don't rebuild each other's images. CI uses
# the default, `latest`. Exported so that `just e2e-image-tag=lane-x e2e`
# reaches the harness too.
e2e-image-tag := env_var_or_default("IRONBGP_E2E_IMAGE_TAG", "latest")
export IRONBGP_E2E_IMAGE_TAG := e2e-image-tag

# Build the gobgpd test image.
# GoBGP only ships Linux binaries, so both images are always Linux containers.
# On Apple Silicon, Docker Desktop runs a native linux/arm64 VM — no QEMU.
_build-gobgpd-image:
    #!/usr/bin/env bash
    set -euo pipefail
    ARCH=$(uname -m | sed 's/x86_64/amd64/;s/aarch64/arm64/')
    echo "Building ironbgp-gobgpd-test:{{e2e-image-tag}} (linux/${ARCH})..."
    docker build \
        --build-arg TARGETARCH="${ARCH}" \
        --build-arg GOBGP_VERSION={{gobgp-version}} \
        -f tools/ironbgp-e2e/Dockerfile \
        -t ironbgp-gobgpd-test:{{e2e-image-tag}} \
        .

# Build the ironbgpd test image (multi-stage Rust build inside Docker).
# Shares its builder stage with the three mock-* images below (all four
# binaries are compiled in one `cargo build` — see Dockerfile.ironbgpd's
# header comment), so build this one first for the others to reuse its cache.
_build-ironbgpd-image:
    #!/usr/bin/env bash
    set -euo pipefail
    echo "Building ironbgp-e2e:{{e2e-image-tag}}..."
    docker build \
        --target ironbgpd \
        -f tools/ironbgp-e2e/Dockerfile.ironbgpd \
        -t ironbgp-e2e:{{e2e-image-tag}} \
        .

# Build the BIRD test image (BIRD 3, built from the release tarball).
_build-bird-image:
    #!/usr/bin/env bash
    set -euo pipefail
    echo "Building ironbgp-bird-test:{{e2e-image-tag}}..."
    docker build \
        -f tools/ironbgp-e2e/Dockerfile.bird \
        -t ironbgp-bird-test:{{e2e-image-tag}} \
        tools/ironbgp-e2e/

_build-frr-image:
    #!/usr/bin/env bash
    set -euo pipefail
    echo "Building ironbgp-frr-test:{{e2e-image-tag}}..."
    docker build \
        -f tools/ironbgp-e2e/Dockerfile.frr \
        -t ironbgp-frr-test:{{e2e-image-tag}} \
        tools/ironbgp-e2e/

# Build the mock RTR server test image — shares Dockerfile.ironbgpd's
# builder stage, so this reuses the compile from _build-ironbgpd-image
# almost for free instead of recompiling the workspace.
_build-mock-rtr-image:
    #!/usr/bin/env bash
    set -euo pipefail
    echo "Building ironbgp-mock-rtr-test:{{e2e-image-tag}}..."
    docker build \
        --target mock-rtr \
        -f tools/ironbgp-e2e/Dockerfile.ironbgpd \
        -t ironbgp-mock-rtr-test:{{e2e-image-tag}} \
        .

# Build the mock BGP peer test image — shares Dockerfile.ironbgpd's
# builder stage (see _build-mock-rtr-image).
_build-mock-bgp-peer-image:
    #!/usr/bin/env bash
    set -euo pipefail
    echo "Building ironbgp-mock-bgp-peer-test:{{e2e-image-tag}}..."
    docker build \
        --target mock-bgp-peer \
        -f tools/ironbgp-e2e/Dockerfile.ironbgpd \
        -t ironbgp-mock-bgp-peer-test:{{e2e-image-tag}} \
        .

# Build the mock BGP dialer test image — shares Dockerfile.ironbgpd's
# builder stage (see _build-mock-rtr-image).
_build-mock-bgp-dialer-image:
    #!/usr/bin/env bash
    set -euo pipefail
    echo "Building ironbgp-mock-bgp-dialer-test:{{e2e-image-tag}}..."
    docker build \
        --target mock-bgp-dialer \
        -f tools/ironbgp-e2e/Dockerfile.ironbgpd \
        -t ironbgp-mock-bgp-dialer-test:{{e2e-image-tag}} \
        .

# Build the mock BGP fault-peer test image — shares Dockerfile.ironbgpd's
# builder stage (see _build-mock-rtr-image).
_build-mock-bgp-fault-peer-image:
    #!/usr/bin/env bash
    set -euo pipefail
    echo "Building ironbgp-mock-bgp-fault-peer-test:{{e2e-image-tag}}..."
    docker build \
        --target mock-bgp-fault-peer \
        -f tools/ironbgp-e2e/Dockerfile.ironbgpd \
        -t ironbgp-mock-bgp-fault-peer-test:{{e2e-image-tag}} \
        .

# Build the mock BGP collision-peer test image — shares Dockerfile.ironbgpd's
# builder stage (see _build-mock-rtr-image).
_build-mock-bgp-collision-peer-image:
    #!/usr/bin/env bash
    set -euo pipefail
    echo "Building ironbgp-mock-bgp-collision-peer-test:{{e2e-image-tag}}..."
    docker build \
        --target mock-bgp-collision-peer \
        -f tools/ironbgp-e2e/Dockerfile.ironbgpd \
        -t ironbgp-mock-bgp-collision-peer-test:{{e2e-image-tag}} \
        .

# Build the mock BGP GR-peer test image — shares Dockerfile.ironbgpd's
# builder stage (see _build-mock-rtr-image).
_build-mock-bgp-gr-peer-image:
    #!/usr/bin/env bash
    set -euo pipefail
    echo "Building ironbgp-mock-bgp-gr-peer-test:{{e2e-image-tag}}..."
    docker build \
        --target mock-bgp-gr-peer \
        -f tools/ironbgp-e2e/Dockerfile.ironbgpd \
        -t ironbgp-mock-bgp-gr-peer-test:{{e2e-image-tag}} \
        .

# Build the mock BGP attr-peer test image — shares Dockerfile.ironbgpd's
# builder stage (see _build-mock-rtr-image).
_build-mock-bgp-attr-peer-image:
    #!/usr/bin/env bash
    set -euo pipefail
    echo "Building ironbgp-mock-bgp-attr-peer-test:{{e2e-image-tag}}..."
    docker build \
        --target mock-bgp-attr-peer \
        -f tools/ironbgp-e2e/Dockerfile.ironbgpd \
        -t ironbgp-mock-bgp-attr-peer-test:{{e2e-image-tag}} \
        .

# Build the mock BGP AS4_PATH-peer test image — shares Dockerfile.ironbgpd's
# builder stage (see _build-mock-rtr-image).
_build-mock-bgp-as4path-peer-image:
    #!/usr/bin/env bash
    set -euo pipefail
    echo "Building ironbgp-mock-bgp-as4path-peer-test:{{e2e-image-tag}}..."
    docker build \
        --target mock-bgp-as4path-peer \
        -f tools/ironbgp-e2e/Dockerfile.ironbgpd \
        -t ironbgp-mock-bgp-as4path-peer-test:{{e2e-image-tag}} \
        .

# Build all test images (idempotent — Docker layer cache keeps rebuilds fast).
e2e-images: _build-gobgpd-image _build-ironbgpd-image _build-bird-image _build-frr-image _build-mock-rtr-image _build-mock-bgp-peer-image _build-mock-bgp-dialer-image _build-mock-bgp-fault-peer-image _build-mock-bgp-collision-peer-image _build-mock-bgp-gr-peer-image _build-mock-bgp-attr-peer-image _build-mock-bgp-as4path-peer-image

# Print the ID of each e2e image under the current tag, so a run's output
# shows which builds it tested. Each test also logs the IDs it resolved
# (visible in nextest's output for a failed test, or with --no-capture).
e2e-image-ids:
    #!/usr/bin/env bash
    set -euo pipefail
    for image in ironbgp-gobgpd-test ironbgp-e2e ironbgp-bird-test ironbgp-frr-test \
        ironbgp-mock-rtr-test ironbgp-mock-bgp-peer-test ironbgp-mock-bgp-dialer-test \
        ironbgp-mock-bgp-fault-peer-test ironbgp-mock-bgp-collision-peer-test \
        ironbgp-mock-bgp-gr-peer-test ironbgp-mock-bgp-attr-peer-test \
        ironbgp-mock-bgp-as4path-peer-test; do
        echo "$image:{{e2e-image-tag}} $(docker image inspect --format '{{"{{"}}.Id{{"}}"}} {{"{{"}}.Created{{"}}"}}' "$image:{{e2e-image-tag}}")"
    done

# Run end-to-end tests.
# Both gobgpd and ironbgpd run as Docker containers on an isolated bridge
# network per test.  BGP is container-to-container — the macOS Docker Desktop
# TCP proxy never touches it.  Only ironbgpd's gRPC port is mapped to the
# host (for IronbgpClient), and HTTP/2 is unaffected by the proxy.
#
# Each test has its own bridge network, and Docker chooses its host ports, so
# tests are safe to run concurrently —
# CI already does (`--test-threads=4`). --test-threads=8 here assumes a
# reasonably powerful local machine; lower it if Docker Desktop's resource
# limits make runs flaky. Requires cargo-nextest — see CONTRIBUTING.md.
# Run end-to-end tests against Docker containers (requires Docker + cargo-nextest)
e2e: e2e-images e2e-image-ids
    cargo clippy -p ironbgp-e2e --all-targets -- -D warnings
    cargo nextest run -p ironbgp-e2e --test-threads 8

# Start the compose dev environment (manual inspection / debugging).
e2e-up:
    #!/usr/bin/env bash
    set -euo pipefail
    ARCH=$(uname -m | sed 's/x86_64/amd64/;s/aarch64/arm64/') \
        docker compose -f tools/ironbgp-e2e/docker-compose.yml up --build -d

# Stop and remove the compose dev environment.
e2e-down:
    docker compose -f tools/ironbgp-e2e/docker-compose.yml down

# Stream logs from the compose dev environment.
e2e-logs:
    docker compose -f tools/ironbgp-e2e/docker-compose.yml logs -f

# ── Lab (containerlab) ────────────────────────────────────────────────────────

# Build a uniquely tagged ironbgpd image for the lab, then deploy, run the
# block-and-unblock scenario, collect evidence and destroy the lab. Needs
# Linux, Docker and containerlab (root or the clab_admins group). Evidence
# goes to $IRONBGP_LAB_OUT (default $TMPDIR/ironbgp-lab). See lab/README.md.
# Usage: just lab   |   just lab --cycles 10   |   just lab --control no-discard
#        just lab --router ceos --router-image ceos:4.32.0F
lab *args:
    #!/usr/bin/env bash
    set -euo pipefail
    tag="ironbgp-lab:$(git rev-parse --short HEAD)$(git diff --quiet HEAD || echo -dirty)-$(date +%s)"
    docker build --target ironbgpd -f tools/ironbgp-e2e/Dockerfile.ironbgpd -t "$tag" .
    cargo run -q -p ironbgp-lab -- run --speaker-image "$tag" {{args}}

# A passing run, then every negative control and harness fault; each must fail
# on its named assertion. Usage: just lab-controls [--router ceos ...]
lab-controls *args:
    #!/usr/bin/env bash
    set -euo pipefail
    tag="ironbgp-lab:$(git rev-parse --short HEAD)$(git diff --quiet HEAD || echo -dirty)-$(date +%s)"
    docker build --target ironbgpd -f tools/ironbgp-e2e/Dockerfile.ironbgpd -t "$tag" .
    cargo run -q -p ironbgp-lab -- controls --speaker-image "$tag" {{args}}

# What the evidence records of a commit show, and what nothing shows (#291).
# Usage: just lab-records [--commit v0.4.0] [--export FILE.jsonl] [RUN_DIRS...]
lab-records *args:
    @cargo run -q -p ironbgp-lab -- records {{args}}

# The route-by-route judge on lab/frr-judge (#287): builds a uniquely tagged
# ironbgpd image, runs the scenarios, judges every route per family.
# Usage: just lab-judge --scenario low        (or all, or a,b,c; see --help)
lab-judge *args:
    #!/usr/bin/env bash
    set -euo pipefail
    tag="ironbgp-lab:$(git rev-parse --short HEAD)$(git diff --quiet HEAD || echo -dirty)-$(date +%s)"
    docker build --build-arg CARGO_PROFILE=release --target ironbgpd -f tools/ironbgp-e2e/Dockerfile.ironbgpd -t "$tag" .
    cargo run -q -p ironbgp-lab -- judge --speaker-image "$tag" {{args}}

# The judge's negative controls: a passing baseline, then each mutant (drop,
# community, delay, duplicate UPDATEs), each of which must fail its named
# verdict in both families. Also builds the lab-mutants image the duplicate
# control needs; that image is never used for anything else.
lab-judge-controls *args:
    #!/usr/bin/env bash
    set -euo pipefail
    base="ironbgp-lab:$(git rev-parse --short HEAD)$(git diff --quiet HEAD || echo -dirty)-$(date +%s)"
    docker build --build-arg CARGO_PROFILE=release --target ironbgpd -f tools/ironbgp-e2e/Dockerfile.ironbgpd -t "$base" .
    docker build --build-arg CARGO_PROFILE=release --target ironbgpd --build-arg CARGO_FEATURES=ironbgpd/lab-mutants \
        -f tools/ironbgp-e2e/Dockerfile.ironbgpd -t "$base-lab-mutants" .
    cargo run -q -p ironbgp-lab -- judge-controls --speaker-image "$base" \
        --mutant-image "$base-lab-mutants" {{args}}

# The origination soak (#286, lab/soak/README.md): a release image, one run, a
# report of ten verdicts. The defaults are the 15-minute stage.
# Usage: just lab-soak --out DIR [--routes N --duration S ...]
lab-soak *args:
    #!/usr/bin/env bash
    set -euo pipefail
    tag="ironbgp-lab:$(git rev-parse --short HEAD)$(git diff --quiet HEAD || echo -dirty)-$(date +%s)"
    docker build --build-arg CARGO_PROFILE=release --target ironbgpd -f tools/ironbgp-e2e/Dockerfile.ironbgpd -t "$tag" .
    cargo run -q --release -p ironbgp-lab -- soak --speaker-image "$tag" {{args}}

# The soak's negative controls: a small run that must pass, then one for each
# fault, which must fail the verdict that watches for it. About 80 minutes.
# The latency limits are loose because the machine may be busy, and the RSS
# limit because so small a process moves by more than 5 % from one cycle to the
# next: each report says so.
lab-soak-controls *args:
    #!/usr/bin/env bash
    set -euo pipefail
    tag="ironbgp-lab:$(git rev-parse --short HEAD)$(git diff --quiet HEAD || echo -dirty)-$(date +%s)"
    docker build --build-arg CARGO_PROFILE=release --target ironbgpd -f tools/ironbgp-e2e/Dockerfile.ironbgpd -t "$tag" .
    cargo run -q --release -p ironbgp-lab -- soak-controls --speaker-image "$tag" \
        --routes 20000 --duration 250 --steady 14 --burst 5 --quiet 6 --settle 3 \
        --toggle 3 --rate 100 --pool 1000 --burst-sizes 100,1000,5000 --burst-gap 1 --router-read 5 \
        --rest-p99-ms 1000 --load-p99-ms 3000 --latency-samples 20 --rss-growth-pct 25 {{args}}

# Watches a running soak in Grafana (http://127.0.0.1:3000) until Ctrl-C.
# Usage: just lab-soak-dashboard RUN_DIR
lab-soak-dashboard run_dir:
    #!/usr/bin/env bash
    set -euo pipefail
    export IRONBGP_SOAK_RUN="$(realpath "{{run_dir}}")"
    export CLAB_LABDIR_BASE="$(mktemp -d)"
    trap 'containerlab destroy -t lab/soak/dashboard.clab.yml --cleanup; rm -rf "$CLAB_LABDIR_BASE"' EXIT
    containerlab deploy -t lab/soak/dashboard.clab.yml
    echo "http://127.0.0.1:${IRONBGP_OBS_GRAFANA_PORT:-3000} - Ctrl-C to stop"
    sleep infinity

# ── Stress ────────────────────────────────────────────────────────────────────

# Run the full-table stress harness (Stage 1 — no Docker required).
# Builds ironbgpd and the stress binary in debug mode, then runs all phases:
#   - ironbgpd: originate 10k / 100k / 500k routes, measure time + RSS
#   - withdrawal: withdraw all 500k, check RSS reclamation
#   - churn: 5× announce/withdraw cycles of 10k routes, check for RSS growth
#   - GoBGP 1:1 comparison: same phases against gobgpd via AddPathStream
#
# Prerequisites: protoc on PATH (brew install protobuf).
# GoBGP comparison also requires: gobgpd 4.x on PATH or in $GOPATH/bin.
# See tools/ironbgp-stress/README.md for full documentation.
stress:
    cargo build -p ironbgpd -p ironbgp-stress
    cargo run -p ironbgp-stress --bin stress

# Same as `stress` but with release builds — use this for numbers worth recording.
stress-release:
    cargo build --release -p ironbgpd -p ironbgp-stress
    ./target/release/stress

# ── MRT replay ───────────────────────────────────────────────────────────────

# Replay an MRT TABLE_DUMP_V2 file against a running ironbgpd (Stage 2 benchmark).
#
# Requires an MRT file (RouteViews or RIPE RIS RIB dump).  Download one with:
#   curl -O https://data.ris.ripe.net/rrc00/latest-bview.gz
#
# Starts ironbgpd on port 1179 (non-privileged) and the MRT replayer, then
# prints the time until the daemon has processed the table (End-of-RIB),
# accepted vs RFC-expected rejected counts, and daemon memory.
#
# Usage:
#   just mrt ./latest-bview.gz
#   just mrt ./latest-bview.gz 5     # five runs, each on a fresh daemon,
#                                    # then the median, minimum and maximum
mrt mrt_file='' runs='1':
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -z "{{mrt_file}}" ]; then
        echo "Usage: just mrt ./latest-bview.gz [runs]"
        exit 1
    fi
    cargo build --release -p ironbgpd -p ironbgp-mrt
    # Kill any leftover ironbgpd holding port 1179 or 51200 from a previous run.
    pkill -x ironbgpd 2>/dev/null || true
    sleep 0.3
    IRONBGPD_PID=
    trap '[ -n "$IRONBGPD_PID" ] && kill $IRONBGPD_PID 2>/dev/null || true' EXIT
    times=(); rss=()
    for i in $(seq {{runs}}); do
        [ {{runs}} -gt 1 ] && echo "━━ run $i of {{runs}} ━━"
        echo "Starting ironbgpd on port 1179..."
        ./target/release/ironbgpd tools/ironbgp-e2e/fixtures/mrt-ironbgpd.toml &
        IRONBGPD_PID=$!
        # The replayer waits for the daemon's gRPC and BGP listeners itself.
        out=$(./target/release/ironbgp-mrt --mrt "{{mrt_file}}" --peer 127.0.0.1:1179 \
            --daemon-pid "$IRONBGPD_PID" | tee /dev/stderr)
        kill $IRONBGPD_PID; wait $IRONBGPD_PID 2>/dev/null || true; IRONBGPD_PID=
        times+=("$(awk '/Processed:/ { sub("s", "", $2); print $2 }' <<<"$out")")
        rss+=("$(awk '/Daemon RSS:/ { print $6 }' <<<"$out")")
    done
    if [ {{runs}} -gt 1 ]; then
        # Median of a column of numbers (mean of the middle two when even).
        median() { sort -n | awk '{ v[NR] = $1 } END { m = int((NR + 1) / 2); print (NR % 2 ? v[m] : (v[m] + v[m + 1]) / 2) }'; }
        echo "━━ {{runs}} runs ━━"
        printf '  Processed: median %ss, min %ss, max %ss\n' \
            "$(printf '%s\n' "${times[@]}" | median)" \
            "$(printf '%s\n' "${times[@]}" | sort -n | head -1)" \
            "$(printf '%s\n' "${times[@]}" | sort -n | tail -1)"
        if [ -n "${rss[0]}" ]; then
            printf '  Daemon RSS: median %s MiB\n' "$(printf '%s\n' "${rss[@]}" | median)"
        fi
    fi

# PR-1 control-plane stall harness: N full-table loaders + a control peer with
# a short hold timer against a real ironbgpd, measuring lock-hold times,
# keepalive spacing and gRPC latency per scenario.
#
# Needs distinct loopback source addresses — on macOS add aliases first (see
# tools/ironbgp-loadtest/README.md). Extra arguments pass through, e.g.:
#   just loadtest ./latest-bview.gz --limit 20000 --scenarios converge,teardown
loadtest mrt_file='' *args:
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -z "{{mrt_file}}" ]; then
        echo "Usage: just loadtest ./latest-bview.gz [loadtest options…]"
        exit 1
    fi
    cargo build --release -p ironbgpd -p ironbgp-loadtest
    ./target/release/loadtest --mrt "{{mrt_file}}" {{args}}

# For changes that should not alter behaviour (performance work, refactors).
# Builds ironbgpd at `ref` in a temporary worktree and from this tree,
# replays the same multi-peer workload from an MRT dump into each (every loader
# replays a different collector peer's view, then a peer drops and returns,
# withdraws, and replaces its routes), and requires identical Loc-RIB and peer
# counters after every phase. See tools/ironbgp-loadtest/src/bin/equivalence.rs.
# Extra arguments pass through, e.g. to also compare everything a peer is sent:
#   just equivalence ./latest-bview.gz main --limit 300 --observer
#
# Check that this tree behaves exactly like a git ref (default main) on a real table
equivalence mrt_file='' ref='main' *args:
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -z "{{mrt_file}}" ]; then
        echo "Usage: just equivalence ./latest-bview.gz [git-ref] [equivalence options…]"
        exit 1
    fi
    src=target/equivalence/baseline-src
    git worktree remove --force "$src" 2>/dev/null || true
    git worktree add --detach "$src" "{{ref}}"
    trap 'git worktree remove --force "$src" 2>/dev/null || true' EXIT
    (cd "$src" && CARGO_TARGET_DIR="$PWD/../baseline-target" cargo build --release -p ironbgpd)
    cargo build --release -p ironbgpd -p ironbgp-loadtest
    ./target/release/equivalence --mrt "{{mrt_file}}" \
        --baseline-bin target/equivalence/baseline-target/release/ironbgpd \
        --candidate-bin target/release/ironbgpd {{args}}

# `just equivalence … --churn`: the observer peer's whole UPDATE stream is
# compared (per prefix, every announcement's exact attribute bytes and every
# withdrawal, step by step), through extra phases: an export-policy change
# toward it and a Graceful Restart of a loader. A full table takes minutes;
# `--limit 200000` is quicker. See tools/ironbgp-loadtest/README.md.
#
# Check that this tree sends peers exactly what a git ref (default main) sends
wire-diff mrt_file='' ref='main' *args:
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -z "{{mrt_file}}" ]; then
        echo "Usage: just wire-diff ./latest-bview.gz [git-ref] [equivalence options…]"
        exit 1
    fi
    just equivalence "{{mrt_file}}" "{{ref}}" --churn {{args}}

# Patches one community onto one prefix in a throwaway worktree of `ref`
# (default HEAD) and passes only if `wire-diff`'s comparison reports it.
# See scripts/wire-diff-control.sh.
#
# Negative control: show that wire-diff catches one changed community
wire-diff-control mrt_file='' ref='HEAD' *args:
    ./scripts/wire-diff-control.sh "{{mrt_file}}" "{{ref}}" {{args}}

# The current releases, not the e2e suite's Debian packages. Versions and
# sources: tools/ironbgp-loadtest/HEADTOHEAD.md. Holo builds from source
# (several minutes the first time).
#
# Build the BIRD, FRR, GoBGP, OpenBGPD, RustyBGP and Holo images the head-to-head benchmark runs
headtohead-images:
    docker build -t h2h-bird:3.4.1 --build-arg BIRD_VERSION=3.4.1 \
        -f tools/ironbgp-loadtest/headtohead/Dockerfile.bird tools/ironbgp-loadtest/headtohead
    docker pull quay.io/frrouting/frr:10.7.1
    docker build -t h2h-gobgp:4.12.0 --build-arg GOBGP_VERSION=4.12.0 \
        -f tools/ironbgp-e2e/Dockerfile tools/ironbgp-e2e
    docker build -t h2h-openbgpd:9.3 \
        -f tools/ironbgp-loadtest/headtohead/Dockerfile.openbgpd tools/ironbgp-loadtest/headtohead
    docker build -t h2h-rustybgp:0.2.0 \
        -f tools/ironbgp-loadtest/headtohead/Dockerfile.rustybgp tools/ironbgp-loadtest/headtohead
    docker build -t h2h-holo:0.9.0 \
        -f tools/ironbgp-loadtest/headtohead/Dockerfile.holo tools/ironbgp-loadtest/headtohead
    docker build -t h2h-exabgp:5.0.15 \
        -f tools/ironbgp-loadtest/headtohead/Dockerfile.exabgp tools/ironbgp-loadtest/headtohead

# Linux and Docker. Method and results: tools/ironbgp-loadtest/HEADTOHEAD.md.
# Extra arguments pass through, e.g. `--peers 1 --runs 1`.
#
# Same full-table workload against ironbgpd, BIRD, FRR, GoBGP, OpenBGPD, RustyBGP and Holo
headtohead mrt_file='' *args: headtohead-images
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -z "{{mrt_file}}" ]; then
        echo "Usage: just headtohead ./latest-bview.gz [headtohead options…]"
        exit 1
    fi
    cargo build --release -p ironbgpd -p ironbgp-loadtest
    ./target/release/headtohead --mrt "{{mrt_file}}" {{args}}

# Linux and Docker. Method and results: tools/ironbgp-loadtest/HEADTOHEAD.md.
# Extra arguments pass through, e.g. `--routes 100000 --runs 1`.
#
# Time ironbgpd, BIRD, FRR, GoBGP, OpenBGPD, ExaBGP and RustyBGP sending N routes to a BIRD receiver
headtohead-outbound *args: headtohead-images
    cargo build --release -p ironbgpd -p ironbgp-loadtest
    ./target/release/headtohead --mode outbound {{args}}

# Linux and Docker. Method: tools/ironbgp-loadtest/HEADTOHEAD.md. Needs the
# BIRD, FRR and GoBGP images of `just headtohead-images`. Extra arguments pass
# through, e.g. `--scenario "best path"` or `--daemons ironbgpd,bird`.
#
# Scripted BGP events into ironbgpd, BIRD, FRR and GoBGP, each outcome compared with the RFCs
headtohead-reference *args:
    cargo build --release -p ironbgpd -p ironbgp-loadtest
    ./target/release/headtohead --mode reference {{args}}

# A seeded, synthetic multi-peer workload against a real ironbgpd, judged by
# what the peers receive. Needs 127.0.0.2-9 (Linux has them; on macOS see
# tools/ironbgp-loadtest/README.md). Smoke by default; arguments pass through:
#   just soak --mode long --duration-secs 86400 --strict-xfail
# PR-6 churn and soak harness (smoke by default)
soak *args:
    cargo build --release -p ironbgpd -p ironbgp-loadtest
    ./target/release/soak {{args}}

# ── Kani ──────────────────────────────────────────────────────────────────────

# Needs Kani 0.68.0: `cargo install --locked kani-verifier --version 0.68.0`,
# then `cargo kani setup` (downloads its own nightly toolchain and CBMC).
# The proofs are behind #[cfg(kani)]; DECISIONS.md ADR-086. About 2 minutes.
# Model-check the prefix, AS number and attribute header proofs (CI's Kani job)
kani:
    cargo kani -p ironbgp-types -p ironbgp-session

# ── Fuzz ──────────────────────────────────────────────────────────────────────

# Compile all fuzz targets (no fuzzing — fast compile check)
fuzz-build:
    PATH="{{nightly-bin}}:$PATH" {{cargo-fuzz-bin}} build --fuzz-dir tools/ironbgp-fuzz

# Smoke-run every target for 60 s each — used by CI.
# Corpus dirs aren't committed (see .gitignore) — cargo-fuzz errors if the
# target directory doesn't exist, so create it on a fresh clone / cache miss.
fuzz-smoke: fuzz-build
    mkdir -p tools/ironbgp-fuzz/corpus/session_framing tools/ironbgp-fuzz/corpus/session_message tools/ironbgp-fuzz/corpus/rtr_pdu tools/ironbgp-fuzz/corpus/bmp_stream tools/ironbgp-fuzz/corpus/client_convert tools/ironbgp-fuzz/corpus/update_rfc7606 tools/ironbgp-fuzz/corpus/open_negotiation tools/ironbgp-fuzz/corpus/prefix_text tools/ironbgp-fuzz/corpus/originated_store tools/ironbgp-fuzz/corpus/fib_journal tools/ironbgp-fuzz/corpus/rib_interner tools/ironbgp-fuzz/corpus/loc_rib_peer_index
    PATH="{{nightly-bin}}:$PATH" {{cargo-fuzz-bin}} run --fuzz-dir tools/ironbgp-fuzz session_framing tools/ironbgp-fuzz/corpus/session_framing -- -max_total_time=60
    PATH="{{nightly-bin}}:$PATH" {{cargo-fuzz-bin}} run --fuzz-dir tools/ironbgp-fuzz session_message tools/ironbgp-fuzz/corpus/session_message -- -max_total_time=60
    PATH="{{nightly-bin}}:$PATH" {{cargo-fuzz-bin}} run --fuzz-dir tools/ironbgp-fuzz rtr_pdu tools/ironbgp-fuzz/corpus/rtr_pdu -- -max_total_time=60
    PATH="{{nightly-bin}}:$PATH" {{cargo-fuzz-bin}} run --fuzz-dir tools/ironbgp-fuzz bmp_stream tools/ironbgp-fuzz/corpus/bmp_stream -- -max_total_time=60
    PATH="{{nightly-bin}}:$PATH" {{cargo-fuzz-bin}} run --fuzz-dir tools/ironbgp-fuzz client_convert tools/ironbgp-fuzz/corpus/client_convert -- -max_total_time=60
    PATH="{{nightly-bin}}:$PATH" {{cargo-fuzz-bin}} run --fuzz-dir tools/ironbgp-fuzz update_rfc7606 tools/ironbgp-fuzz/corpus/update_rfc7606 -- -max_total_time=60
    PATH="{{nightly-bin}}:$PATH" {{cargo-fuzz-bin}} run --fuzz-dir tools/ironbgp-fuzz open_negotiation tools/ironbgp-fuzz/corpus/open_negotiation -- -max_total_time=60
    PATH="{{nightly-bin}}:$PATH" {{cargo-fuzz-bin}} run --fuzz-dir tools/ironbgp-fuzz prefix_text tools/ironbgp-fuzz/corpus/prefix_text -- -max_total_time=60
    PATH="{{nightly-bin}}:$PATH" {{cargo-fuzz-bin}} run --fuzz-dir tools/ironbgp-fuzz originated_store tools/ironbgp-fuzz/corpus/originated_store -- -max_total_time=60
    PATH="{{nightly-bin}}:$PATH" {{cargo-fuzz-bin}} run --fuzz-dir tools/ironbgp-fuzz fib_journal tools/ironbgp-fuzz/corpus/fib_journal -- -max_total_time=60
    PATH="{{nightly-bin}}:$PATH" {{cargo-fuzz-bin}} run --fuzz-dir tools/ironbgp-fuzz rib_interner tools/ironbgp-fuzz/corpus/rib_interner -- -max_total_time=60
    PATH="{{nightly-bin}}:$PATH" {{cargo-fuzz-bin}} run --fuzz-dir tools/ironbgp-fuzz loc_rib_peer_index tools/ironbgp-fuzz/corpus/loc_rib_peer_index -- -max_total_time=60

# Extended fuzzing of the framing decode path — runs until Ctrl-C, grows corpus
fuzz-framing corpus="tools/ironbgp-fuzz/corpus/session_framing":
    mkdir -p {{corpus}}
    PATH="{{nightly-bin}}:$PATH" {{cargo-fuzz-bin}} run --fuzz-dir tools/ironbgp-fuzz session_framing {{corpus}}

# Extended fuzzing of the message decode path — runs until Ctrl-C, grows corpus
fuzz-message corpus="tools/ironbgp-fuzz/corpus/session_message":
    mkdir -p {{corpus}}
    PATH="{{nightly-bin}}:$PATH" {{cargo-fuzz-bin}} run --fuzz-dir tools/ironbgp-fuzz session_message {{corpus}}

# Extended fuzzing of the RTR PDU decode path — runs until Ctrl-C, grows corpus
fuzz-rtr-pdu corpus="tools/ironbgp-fuzz/corpus/rtr_pdu":
    mkdir -p {{corpus}}
    PATH="{{nightly-bin}}:$PATH" {{cargo-fuzz-bin}} run --fuzz-dir tools/ironbgp-fuzz rtr_pdu {{corpus}}

# Origination capacity: ironbgpd vs GoBGP originating up to millions of
# prefixes through their APIs and advertising them to BIRD receivers (Docker).
# See tools/ironbgp-stress/README.md. Extra arguments go to the harness, e.g.
#   just capacity --scales 3000000 --receivers 1 --extended-messages
capacity *ARGS:
    cargo build --release -p ironbgpd -p ironbgp-stress
    ./target/release/capacity {{ARGS}}

# Where ironbgpd gives out, and whether it does so safely: `climb`, `exhaust`,
# `bursts` and `controls`. No Docker. See tools/ironbgp-stress/README.md.
#   just limits climb --family ipv6
limits *ARGS:
    cargo build --release -p ironbgpd -p ironbgp-stress
    ./target/release/limits {{ARGS}}
