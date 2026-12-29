#!/usr/bin/env bash
# What deploy.yml must and must not do, against a real host that can be thrown
# away: a VM with systemd, never one in use.
#
#   tests/scenarios.sh INVENTORY SETUP PROGRAMS_A PROGRAMS_B
#
# SETUP is a file for -e @: a setup whose sessions can come up from that host,
# with md5_password on a peer. PROGRAMS_A and _B are directories with two
# different builds. The host must be new, or one this script was run on before.
set -euo pipefail
[ $# -eq 4 ] || { sed -n '2,10p' "$0"; exit 2; }
inventory=$(realpath "$1") setup=$(realpath "$2") a=$(realpath "$3") b=$(realpath "$4")
cd "$(dirname "$0")/.."
log=$(mktemp)
trap 'rm -f "$log"' EXIT

play() { ansible-playbook -i "$inventory" deploy.yml -e "@$setup" "$@" >"$log" 2>&1; }
version() { printf -- '-e ironbgp_version=scenario-%s -e ironbgp_programs=%s' "$1" "$2"; }
on_host() { ansible -i "$inventory" ironbgp -b -m ansible.builtin.shell -a "$1" 2>/dev/null | tail -n +2; }
# The process, its program and the configuration in place.
state() {
  # shellcheck disable=SC2016
  on_host 'p=$(systemctl show --value -p MainPID ironbgpd); echo $p; readlink /proc/$p/exe; sha256sum /etc/ironbgpd/ironbgpd.toml'
}
fail() { echo "FAILED: $1"; tail -40 "$log"; exit 1; }
ok() { echo "ok: $1"; }
# shellcheck disable=SC2046
A() { play $(version a "$a") "$@"; }
# shellcheck disable=SC2046
B() { play $(version b "$b") "$@"; }

A -e ironbgp_restart=true || fail "the first deployment"
ok "deploys, and every session comes up"

before=$(state)
A || fail "the second run"
grep -q 'changed=0 ' "$log" || fail "the second run changed something"
[ "$(state)" = "$before" ] || fail "the second run touched the daemon"
ok "a second run changes nothing"

if A -e '{"ironbgp_daemon": {"local_as": 0, "bgp_id": "192.0.2.1"}}'; then
  fail "an invalid configuration was accepted"
fi
grep -q 'AS 0 is reserved' "$log" || fail "refused, but not for the configuration"
[ "$(state)" = "$before" ] || fail "an invalid configuration changed something"
ok "an invalid configuration is refused, with the reason, and the old one kept"

for run in first second; do
  B -e ironbgp_check_sessions=false || fail "a new version without a restart"
  grep -q 'still runs with' "$log" || fail "the $run run does not say that a restart is due"
  [ "$(state)" = "$before" ] || fail "restarted without being told to"
done
ok "a new version does not restart the daemon, and each run says that it is due"

B -e ironbgp_restart=true || fail "the restart"
state | grep -q '/opt/ironbgp/scenario-b/bin/ironbgpd' || fail "the new version does not run"
ok "restarts into the new version when told to"

A -e ironbgp_restart=true || fail "going back"
state | grep -q '/opt/ironbgp/scenario-a/bin/ironbgpd' || fail "the old version does not run"
ok "goes back to the old version"

before=$(state)
# shellcheck disable=SC2046
if play $(version a "$b"); then fail "other programs were accepted under the same version"; fi
[ "$(state)" = "$before" ] || fail "refused, but something changed"
ok "a version's name keeps its programs"

password=$(sed -nE 's/.*md5_password: *"?([^" ]+)"?.*/\1/p' "$setup" | head -1)
[ -n "$password" ] || fail "the setup has no md5_password to look for"
A -vvv --diff -e ironbgp_restart=true -e '{"ironbgp_session_wait": 181}' || fail "the verbose run"
if grep -qF -- "$password" "$log"; then fail "the password is in the output"; fi
ok "the password is not shown, even with -vvv --diff"
