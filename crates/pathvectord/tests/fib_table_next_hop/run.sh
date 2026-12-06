#!/usr/bin/env bash
# Builds the working tree's pathvectord and CLI for Linux and runs lab.sh in a
# disposable Docker container, which has its own network namespace.
#
# The container and the two cache volumes are used by nothing else: it does not
# touch the e2e images or the `just lint-linux` volumes.
#
# Results are written to the folder given as the first argument, or to a new
# temporary folder. Exit status is lab.sh's.

set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../../../.." && pwd)
OUT=${1:-$(mktemp -d)}
mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)

docker run --rm --privileged --name "pathvector-fib-table-lab-$$" \
    -v "$ROOT:/workspace:ro" \
    -v "$OUT:/out" \
    -v pathvector-fib-table-lab-registry:/usr/local/cargo/registry \
    -v pathvector-fib-table-lab-target:/target \
    -w /workspace \
    -e CARGO_TARGET_DIR=/target \
    -e SCENARIOS \
    rust:1.88-bookworm bash -c '
        set -euo pipefail
        apt-get update -qq
        apt-get install -y -qq protobuf-compiler iproute2 bird2 procps bsdextrautils >/dev/null
        cargo build -q -p pathvectord -p pathvector
        OUT=/out PATHVECTORD=/target/debug/pathvectord PATHVECTOR=/target/debug/pathvector \
            exec crates/pathvectord/tests/fib_table_next_hop/lab.sh'
