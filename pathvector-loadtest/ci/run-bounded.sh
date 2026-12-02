#!/usr/bin/env bash
# Runs the soak harness under a hard time cap, for CI. Linux only (GNU timeout).
#
#   run-bounded.sh smoke|long DURATION_SECS [SEED]
#
# DURATION_SECS is the workload time of a long run (ignored for smoke) and may
# not exceed 18000. The whole process is stopped, still writing its evidence,
# well inside the 6 hours GitHub allows a hosted job. This is not how the
# 24-hour release soak is run: see ../README.md.
#
# Environment: SOAK_BIN, SOAK_OUT, SOAK_NOTE, SOAK_REQUIRE (hook names or issues
# separated by spaces), SOAK_STRICT_XFAIL (true|false).
set -euo pipefail

readonly MAX_DURATION=18000
# Beyond the workload: setup, held-back advertisements, hooks and the restart.
readonly OVERHEAD=1800

die() {
    echo "run-bounded: $*" >&2
    exit 2
}

mode=${1:-}
duration=${2:-}
seed=${3:-}

case $mode in
    smoke | long) ;;
    *) die "mode must be smoke or long, not '$mode'" ;;
esac
[[ $duration =~ ^[0-9]{1,6}$ ]] || die "duration must be a number of seconds"
duration=$((10#$duration))
((duration >= 1 && duration <= MAX_DURATION)) ||
    die "duration must be 1 to $MAX_DURATION seconds, not $duration"
[[ -z $seed || $seed =~ ^[0-9]{1,19}$ ]] || die "seed must be a number"

args=(--mode "$mode" --out "${SOAK_OUT:-target/soak/evidence}" --note "${SOAK_NOTE:-}")
[[ -z $seed ]] || args+=(--seed "$seed")
if [[ $mode == long ]]; then
    args+=(--duration-secs "$duration")
    cap=$((duration + OVERHEAD))
else
    cap=$OVERHEAD
fi
read -ra require <<<"${SOAK_REQUIRE:-}"
for hook in ${require[@]+"${require[@]}"}; do
    [[ $hook =~ ^#?[a-z0-9-]+$ ]] || die "not a hook name or issue: '$hook'"
    args+=(--require "$hook")
done
[[ ${SOAK_STRICT_XFAIL:-false} != true ]] || args+=(--strict-xfail)

# TERM first, so the harness writes its evidence; KILL only if that stalls.
exec timeout --signal=TERM --kill-after=120 "$cap" \
    "${SOAK_BIN:-target/release/soak}" "${args[@]}"
