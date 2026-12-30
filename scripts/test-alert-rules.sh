#!/usr/bin/env bash
# Tests the alert rules in deploy/monitoring with promtool, and checks the
# configuration of everything its compose.yml starts. Needs Docker.
set -euo pipefail
cd "$(dirname "$0")/../deploy/monitoring"
docker compose config --quiet
image() { docker compose config --images | grep "^prom/$1:"; }
run() { docker run --rm --volume "$PWD:/rules:ro" --workdir /rules --entrypoint "$@"; }
prometheus=$(image prometheus)
alertmanager=$(image alertmanager)
run promtool "$prometheus" test rules ironbgp-alerts.test.yml
run promtool "$prometheus" check config prometheus.yml
run amtool "$alertmanager" check-config alertmanager.yml alertmanager.example.yml
