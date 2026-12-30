#!/usr/bin/env bash
# Point tags at an image that was pushed by digest.
#
#   tag-image.sh <image> <digest> <image:tag>...
#
# Then check that each tag names that digest: the attestations are for it, so
# a tag on anything else could not be verified.
set -euo pipefail
image=$1 digest=$2
shift 2
[ $# -gt 0 ] || { echo "::error::no tags given"; exit 1; }
args=()
for tag in "$@"; do args+=(--tag "$tag"); done
docker buildx imagetools create "${args[@]}" "$image@$digest"
for tag in "$@"; do
  got=$(docker buildx imagetools inspect "$tag" --format '{{.Manifest.Digest}}')
  [ "$got" = "$digest" ] || { echo "::error::$tag is $got, not $digest"; exit 1; }
done
