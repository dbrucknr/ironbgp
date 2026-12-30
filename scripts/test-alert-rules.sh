#!/usr/bin/env bash
# Tests the alert rules in deploy/monitoring with promtool, and checks the
# example Alertmanager configuration with amtool. Needs Docker.
set -euo pipefail
cd "$(dirname "$0")/../deploy/monitoring"
prometheus=prom/prometheus@sha256:d936808bdea528155c0154a922cd42fd75716b8bb7ba302641350f9f3eaeba09
alertmanager=prom/alertmanager@sha256:27c475db5fb156cab31d5c18a4251ac7ed567746a2483ff264516437a39b15ba
run() { docker run --rm --volume "$PWD:/rules:ro" --workdir /rules --entrypoint "$@"; }
run promtool "$prometheus" test rules ironbgp-alerts.test.yml
run amtool "$alertmanager" check-config alertmanager.example.yml
