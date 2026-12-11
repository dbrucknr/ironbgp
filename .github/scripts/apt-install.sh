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
sudo find /etc/apt/sources.list.d -type f \( -name '*.list' -o -name '*.sources' \) \
  -exec grep -lE 'packages\.microsoft\.com|ppa\.launchpadcontent\.net|download\.docker\.com' {} + \
  | xargs -r sudo rm -f
sudo apt-get update
sudo apt-get install -y --no-install-recommends "$@"
