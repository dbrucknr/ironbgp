#!/usr/bin/env bash
# Type-checks the workspace's tests for a macOS target from Linux, so code
# that only builds on Linux (a Linux-only `nix`/`libc` item without a `cfg`
# gate) fails CI instead of a developer's macOS build (issue #519).
#
#   scripts/check-macos-tests.sh [target]   # default aarch64-apple-darwin
#
# Needs the target's standard library: `rustup target add <target>`.
#
# Only Rust is checked; nothing is compiled to native code or linked. The
# C dependencies cannot be cross-compiled without a macOS SDK, so:
# - their build scripts get a stub C compiler that writes empty object files
#   (cc-rs then archives them), and
# - tikv-jemalloc-sys, whose build script runs `configure`, has its build
#   script replaced by a `links` override, as Cargo allows for any `links`
#   package.
# Extra arguments go to `cargo check` (e.g. `-p ironbgpd`); without any, the
# whole workspace's tests are checked. RUSTFLAGS is honoured, so CI runs it
# with `-D warnings`: a test helper left unused off Linux fails too.
set -euo pipefail

target=${1:-aarch64-apple-darwin}
[ $# -gt 0 ] && shift
[ $# -gt 0 ] || set -- --workspace

stub=$(mktemp -d)
trap 'rm -rf "$stub"' EXIT
cat >"$stub/cc" <<'EOF'
#!/bin/sh
for a in "$@"; do
  case "$a" in
    -Fo*) : >"${a#-Fo}" ;;
    *.o | *.obj) : >"$a" ;;
  esac
done
exit 0
EOF
chmod +x "$stub/cc"

var=${target//-/_}
export "CC_${var}=$stub/cc"
export "AR_${var}=${AR_FOR_MACOS_CHECK:-ar}"

cargo check --tests --target "$target" \
    --config "target.${target}.jemalloc.root=\"/nonexistent\"" \
    "$@"
