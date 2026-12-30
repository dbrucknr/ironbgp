#!/usr/bin/env bash
# Scan a published artifact for known vulnerabilities.
#
#   vuln-scan.sh gate|report <name> <source>
#
# <source> is anything grype reads: `dir:<path>`, `registry:<image>@<digest>`.
# The policy (DECISIONS.md, ADR-115):
#   - a High or Critical finding with a fixed version available fails `gate`,
#     and is a warning in `report`;
#   - every other High or Critical finding is listed in the job summary and never
#     fails: there is nothing to update to;
#   - a scan that could not run (no database, unreadable artifact) always fails.
# To accept a finding, add it to `ignore:` in the repository's .grype.yaml with
# the reason. It is named here because grype looks for it only in the current
# directory, and release-assets.sh scans from another.
#
# GRYPE names the grype binary (default: grype on PATH).
set -euo pipefail
mode=$1 name=$2 source=$3
case $mode in gate | report) ;; *) echo "mode must be gate or report, not $mode" >&2; exit 64 ;; esac
summary=${GITHUB_STEP_SUMMARY:-/dev/stdout}
out=$(mktemp)
trap 'rm -f "$out"' EXIT

config=$(cd "$(dirname "$0")/../.." && pwd)/.grype.yaml
args=()
if [ -f "$config" ]; then args=(--config "$config"); fi
"${GRYPE:-grype}" "$source" -o "json=$out" "${args[@]}"

severe='.matches[] | select(.vulnerability.severity == "High" or .vulnerability.severity == "Critical")'
row='[.vulnerability.severity, .vulnerability.id, .artifact.name, .artifact.version, (.vulnerability.fix.versions | join(", "))]'
fixable=$(jq -r "$severe | select(.vulnerability.fix.state == \"fixed\") | $row | @tsv" "$out" | sort -u)
unfixed=$(jq -r "$severe | select(.vulnerability.fix.state != \"fixed\") | $row | @tsv" "$out" | sort -u)

table() {
  echo "| Severity | Advisory | Package | Installed | Fixed in |"
  echo "|---|---|---|---|---|"
  awk -F'\t' '{print "| " $1 " | " $2 " | " $3 " | " $4 " | " $5 " |"}' <<<"$1"
}
{
  echo "### $name: High and Critical vulnerabilities"
  if [ -n "$fixable" ]; then echo; echo "**A fix is available:**"; echo; table "$fixable"; fi
  if [ -n "$unfixed" ]; then echo; echo "No fix is available:"; echo; table "$unfixed"; fi
  if [ -z "$fixable$unfixed" ]; then echo; echo "None."; fi
  echo
} >>"$summary"

[ -n "$fixable" ] || exit 0
message="$name: $(wc -l <<<"$fixable") High or Critical findings have a fix: $(cut -f2,3 <<<"$fixable" | tr '\t\n' ' ;')"
if [ "$mode" = gate ]; then
  echo "::error::$message"
  exit 1
fi
echo "::warning::$message"
