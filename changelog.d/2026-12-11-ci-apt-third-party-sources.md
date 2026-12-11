## CI: package installs no longer fail when a runner's third-party apt source fails

Every CI and release job that installs Ubuntu packages now goes through
`.github/scripts/apt-install.sh`, which removes the runner image's unused
third-party apt sources (packages.microsoft.com, Launchpad PPAs, Docker's
repository) before `apt-get update`. On 2026-12-11 packages.microsoft.com
answered 403 and failed jobs before any project code ran.
