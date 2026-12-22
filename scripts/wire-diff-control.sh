#!/usr/bin/env bash
# Negative control for `just wire-diff`: shows that the wire-level comparison
# fails when the candidate sends one changed community on one prefix.
#
#   scripts/wire-diff-control.sh ./latest-bview.gz [ref] [equivalence options…]
#
# Builds this tree's ironbgpd as the baseline, then a throwaway worktree of
# `ref` (default HEAD) with a one-line patch in
# crates/ironbgpd/src/outbound.rs: every IPv4 announcement of 198.18.0.1/32
# (the harness's own phase-1 sentinel from loader 0) also carries COMMUNITIES
# 64512:1. Nothing else changes, and the Loc-RIB is untouched. Runs
# `equivalence --churn` between the two and passes only if it reports
# DIFFERENT (exit 1). The patched code is never committed: the worktree is
# removed on exit.
set -euo pipefail

mrt=${1:?usage: scripts/wire-diff-control.sh ./latest-bview.gz [ref] [equivalence options…]}
ref=${2:-HEAD}
shift $(($# >= 2 ? 2 : 1))

root=$(git rev-parse --show-toplevel)
cd "$root"
src=target/wire-diff/control-src
git worktree remove --force "$src" 2>/dev/null || true
git worktree add --detach "$src" "$ref" >/dev/null
trap 'git worktree remove --force "$src" 2>/dev/null || true' EXIT

file=$src/crates/ironbgpd/src/outbound.rs
anchor='    let rare = route.rare_or_default();'
patch='    if route.nlri.to_string() == "198.18.0.1/32" { attrs.push(PathAttribute::Communities(vec![ironbgp_types::Community::new(0xFC00_0001)])); }'
# The first occurrence is in route_to_attributes (IPv4).
line=$(grep -nF -m1 -- "$anchor" "$file" | cut -d: -f1)
if [ -z "$line" ]; then
    echo "control: anchor not found in $file; update this script" >&2
    exit 2
fi
sed -i "${line}i\\${patch}" "$file"
echo "control: patched $file at line $line:"
git -C "$src" diff --stat
git -C "$src" diff | grep '^+ ' || true

cargo build --release -p ironbgpd -p ironbgp-loadtest
(cd "$src" && CARGO_TARGET_DIR="$root/target/wire-diff/control-target" cargo build --release -p ironbgpd)

set +e
./target/release/equivalence --mrt "$mrt" \
    --baseline-bin target/release/ironbgpd \
    --candidate-bin target/wire-diff/control-target/release/ironbgpd \
    --work-dir target/wire-diff/control-run --churn "$@"
status=$?
set -e
case $status in
    1) echo "control: PASS: the patched build was reported DIFFERENT" ;;
    0) echo "control: FAIL: the patched build was reported EQUIVALENT" >&2; exit 1 ;;
    *) echo "control: FAIL: the run did not complete (exit $status)" >&2; exit 1 ;;
esac
