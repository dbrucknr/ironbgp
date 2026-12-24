#!/usr/bin/env bash
# Prepare the release's files in <dir>, which holds the build jobs' archives:
# an SBOM for each archive, a vulnerability gate on each, and SHA256SUMS over
# all of them.
#
#   release-assets.sh <dir> <number of archives expected>
#
# An archive holds one binary, named as the archive's name begins
# (ironbgpd-v1.2.3-<target>.tar.gz holds ironbgpd).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
cd "$1"
expected=$2
shopt -s nullglob
archives=(*.tar.gz)
[ "${#archives[@]}" -eq "$expected" ] || {
  echo "::error::expected $expected archives, found ${#archives[@]}: ${archives[*]}"
  exit 1
}
failed=0
for archive in "${archives[@]}"; do
  binary=${archive%%-*}
  unpacked=$(mktemp -d)
  tar -xzf "$archive" -C "$unpacked"
  "$here/sbom.sh" "dir:$unpacked" "${archive%.tar.gz}.spdx.json" "$binary" tokio
  # Every archive is scanned before any failure is reported.
  "$here/vuln-scan.sh" gate "$archive" "dir:$unpacked" || failed=1
  rm -r "$unpacked"
done
[ "$failed" -eq 0 ] || exit 1
sha256sum -- *.tar.gz *.spdx.json >SHA256SUMS
cat SHA256SUMS
