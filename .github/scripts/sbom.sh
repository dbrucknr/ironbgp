#!/usr/bin/env bash
# Write the SBOM (SPDX JSON) of a published artifact, and check it is not blind.
#
#   sbom.sh <source> <output> <crate>...
#
# <source> is anything syft reads: `dir:<path>`, `registry:<image>@<digest>`.
# Each <crate> must be listed. syft finds the Rust crates in a binary only if it
# was built with `cargo auditable`. Without that the SBOM leaves them out and
# grype reports nothing about them, which looks the same as nothing to report.
#
# SYFT names the syft binary (default: syft on PATH).
set -euo pipefail
source=$1 output=$2
shift 2
"${SYFT:-syft}" scan "$source" -o "spdx-json=$output"
for crate in "$@"; do
  jq -e --arg p "pkg:cargo/$crate@" \
    'any(.packages[].externalRefs[]?; .referenceLocator | startswith($p))' "$output" >/dev/null || {
    echo "::error::$output does not list the crate $crate: was the binary built with cargo auditable?"
    exit 1
  }
done
echo "$output: $(jq '.packages | length' "$output") packages"
