#!/usr/bin/env bash
# Install Ubuntu packages on a GitHub-hosted runner.
#
# The runner image ships third-party apt sources this project never uses
# (packages.microsoft.com among them). When one of them fails, `apt-get update`
# exits non-zero and the job fails before any of our code runs: on 2026-12-11
# packages.microsoft.com answered 403 "no longer signed" and failed Lint on
# main (run 48878101762) and Test on #514. Our packages come from the Ubuntu
# archive, so the third-party sources are removed first.
set -euo pipefail
shopt -s nullglob
for f in /etc/apt/sources.list.d/*.list /etc/apt/sources.list.d/*.sources; do
  # grep exits 1 when nothing matches (keep the file) and 2 on a real error.
  if grep -qE 'packages\.microsoft\.com|ppa\.launchpadcontent\.net|download\.docker\.com' "$f"; then
    sudo rm -f "$f"
  else
    rc=$?
    [ "$rc" -eq 1 ] || exit "$rc"
  fi
done
sudo apt-get update
sudo apt-get install -y --no-install-recommends "$@"
