#!/usr/bin/env bash
# What deploy.yml must and must not do, against a real host that can be thrown
# away: a VM with systemd, never one in use.
#
#   tests/scenarios.sh INVENTORY SETUP PROGRAMS_A PROGRAMS_B
#
# SETUP is a file for -e @: a setup whose sessions can come up from that host,
# with health_port, fib_install: false and md5_password on a peer. PROGRAMS_A and
# _B are directories with two different builds. The host must be new, or one this
# script was run on before.
set -euo pipefail
[ $# -eq 4 ] || { sed -n '2,11p' "$0"; exit 2; }
inventory=$(realpath "$1") setup=$(realpath "$2") a=$(realpath "$3") b=$(realpath "$4")
cd "$(dirname "$0")/.."
log=$(mktemp)
other=$(mktemp --suffix=.yml)
trap 'rm -f "$log" "$other" "$other.relative" "$other.home"' EXIT
for key in health_port fib_install; do
  grep -q "^  $key:" "$setup" || { echo "the setup has no $key"; exit 2; }
done

play() { ansible-playbook -i "$inventory" deploy.yml -e "@$setup" "$@" >"$log" 2>&1; }
version() { printf -- '-e ironbgp_version=scenario-%s -e ironbgp_programs=%s' "$1" "$2"; }
on_host() { ansible -i "$inventory" ironbgp -b -m ansible.builtin.shell -a "$1" 2>/dev/null | tail -n +2; }
# The process, its program and the configuration in place.
state() {
  # shellcheck disable=SC2016
  on_host 'p=$(systemctl show --value -p MainPID ironbgpd); echo $p; readlink /proc/$p/exe; sha256sum /etc/ironbgpd/ironbgpd.toml'
}
installed() { on_host 'readlink /usr/local/bin/ironbgpd /usr/local/bin/ironbgp; ls -A /etc/ironbgpd'; }
fail() { echo "FAILED: $1"; tail -40 "$log"; exit 1; }
ok() { echo "ok: $1"; }
# shellcheck disable=SC2046
A() { play $(version a "$a") "$@"; }
# shellcheck disable=SC2046
B() { play $(version b "$b") "$@"; }

# As on a new host: there is no configuration, and a refused one leaves none.
on_host 'systemctl reset-failed; systemctl disable --now ironbgpd; rm -f /etc/ironbgpd/ironbgpd.toml' >/dev/null || true
if A -e '{"ironbgp_daemon": {"local_as": 0, "bgp_id": "192.0.2.1"}}'; then
  fail "an invalid first configuration was accepted"
fi
grep -q 'AS 0 is reserved' "$log" || fail "refused, but not for the configuration"
# shellcheck disable=SC2016
[ -z "$(on_host 'cd /etc/ironbgpd; for f in ironbgpd.toml ironbgpd.toml.new; do [ ! -e $f ] || echo $f; done')" ] || fail "left a configuration behind"
[ -z "$(on_host 'systemctl list-units --failed --no-legend "run-*"')" ] || fail "left a failed unit behind"
ok "an invalid first configuration leaves none, nor a failed unit"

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

sed 's|^  health_port:.*|&\n  planned_restart_record: /etc/ironbgpd/ironbgpd.toml|' "$setup" >"$other"
if A -e "@$other"; then fail "a record in the configuration file was accepted"; fi
grep -q 'the planned-restart record' "$log" || fail "refused, but not for the path"
[ "$(state)" = "$before" ] || fail "refused the path, but something changed"
ok "a path that is the configuration file is refused"

# Saved state this version cannot read, with the configuration as it is and with
# another one: the two are checked in different steps.
files=$(installed)
sed 's/^  health_port:.*/  health_port: 9280/' "$setup" >"$other"
on_host 'echo "version = 99" > /etc/ironbgpd/dynamic_peers.toml'
for config in "$setup" "$other"; do
  if B -e "@$config"; then fail "saved peers it cannot read were accepted"; fi
  grep -q 'dynamic_peers.toml' "$log" || fail "refused, but not for the saved peers"
  [ "$(state)" = "$before" ] || fail "refused saved peers, but something changed"
done
on_host 'rm /etc/ironbgpd/dynamic_peers.toml'
[ "$(installed)" = "$files" ] || fail "refused saved peers, but left something behind"
ok "saved peers that the new version cannot read are found before anything changes"

for run in first second; do
  B || fail "a new version without a restart"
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

# shellcheck disable=SC2016
on_host 'for try in $(seq 20); do
    systemctl restart ironbgpd; sleep 0.2; touch /etc/ironbgpd/ironbgpd.toml
    at=$(date -d "$(systemctl show --value -p ExecMainStartTimestamp ironbgpd)" +%s)
    [ "$at" != "$(stat -c %Z /etc/ironbgpd/ironbgpd.toml)" ] || { echo same second; exit; }
    systemctl reset-failed ironbgpd
  done' | grep -q 'same second' || fail "could not write the configuration in the second of a start"
A || fail "a configuration from the second of the start"
grep -q 'still runs with' "$log" || fail "a configuration from just after the start is not noticed"
A -e ironbgp_restart=true || fail "the restart for it"
A || fail "the run after it"
if grep -q 'still runs with' "$log"; then fail "a restart is still due after the restart"; fi
ok "a configuration written in the second of a start, but after it, needs a restart"

before=$(state)
# shellcheck disable=SC2046
if play $(version a "$b"); then fail "other programs were accepted under the same version"; fi
[ "$(state)" = "$before" ] || fail "refused, but something changed"
ok "a version's name keeps its programs"

before=$(state | head -1)
A -e "@$other" || fail "a setup that the running daemon does not have yet"
grep -q 'still runs with' "$log" || fail "does not say that a restart is due"
[ "$(state | head -1)" = "$before" ] || fail "restarted without being told to"
ok "a setup that waits for a restart is not checked against the running daemon"

# Another address and port, mutual TLS, and paths relative to the configuration.
# shellcheck disable=SC2016
on_host 'set -e; mkdir -p /etc/ironbgpd/tls; cd /etc/ironbgpd/tls
  openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj /CN=ca -keyout ca.key -out ca.pem
  for n in server client; do
    openssl req -newkey rsa:2048 -nodes -subj /CN=$n -keyout $n.key -out $n.csr
    printf "subjectAltName=DNS:$n.example" > $n.ext
    openssl x509 -req -in $n.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 2 -extfile $n.ext -out $n.pem
  done
  chown root:root server.key; chmod 600 server.key' >"$log"
sed 's/^  health_port:.*/  health_port: 9280\
  health_address: "0.0.0.0"\
  grpc_port: 50151\
  management:\
    address: "0.0.0.0"\
    tls:\
      certificate: tls\/server.pem\
      private_key: tls\/server.key\
      client_ca: tls\/ca.pem\
      read_clients: ["dns:client.example"]/' "$setup" >"$other"
before=$(state)
if A -e "@$other" -e ironbgp_restart=true; then fail "no client certificate was asked for"; fi
grep -q 'ironbgp_client.tls_ca' "$log" || fail "refused, but not for the client's certificate"
[ "$(state)" = "$before" ] || fail "refused, but something changed"
tls=/etc/ironbgpd/tls
with_tls() {
  A -e "@$other" -e ironbgp_restart=true -e "{\"ironbgp_client\": {\"tls_ca\": \"$tls/ca.pem\",
    \"tls_cert\": \"$tls/client.pem\", \"tls_key\": \"$tls/client.key\",
    \"tls_server_name\": \"server.example\"}}"
}
if with_tls; then fail "a key that the daemon cannot read was accepted"; fi
grep -q 'server.key' "$log" || fail "refused, but not for the key"
[ "$(state)" = "$before" ] || fail "refused the key, but something changed"
ok "a key that only root can read is refused, and the daemon goes on"
on_host "chgrp ironbgpd $tls/server.key; chmod 640 $tls/server.key"
# In /home, where its user could read it and the service cannot.
on_host "mkdir -m 755 /home/scenario; cp -p $tls/server.key /home/scenario/"
sed 's|tls/server.key|/home/scenario/server.key|' "$other" >"$other.home"
if A -e "@$other.home" -e ironbgp_restart=true -e ironbgp_check_sessions=false; then
  fail "a key that the service cannot see was accepted"
fi
grep -q '/home/scenario/server.key' "$log" || fail "refused, but not for the key in /home"
[ "$(state)" = "$before" ] || fail "refused the key in /home, but something changed"
on_host 'rm -r /home/scenario'
ok "a key that the service's restrictions hide is refused"
with_tls || fail "mutual TLS on another port"
ok "checks the sessions over mutual TLS, on the setup's own ports"

# fib_required: not ready unless it may change kernel routes. Without the settings
# that cannot be combined with installing them.
sed -E 's/^  fib_install:.*/  fib_install: true\n  fib_required: true\n  fib_table: 1000\n  next_hop_table: 254/
  /^  (forwarding_state_after_|graceful_restart_time|restart_marker|replay_timeout|shutdown_mode)/d' "$setup" >"$other"
before=$(state)
on_host 'echo "version = 99" > /etc/ironbgpd/ironbgpd.toml.fib-journal'
if A -e "@$other" -e ironbgp_restart=true; then fail "a journal it cannot read was accepted"; fi
grep -q 'fib-journal' "$log" || fail "refused, but not for the journal"
[ "$(state)" = "$before" ] || fail "refused the journal, but something changed"
on_host 'rm /etc/ironbgpd/ironbgpd.toml.fib-journal'
ok "a journal of kernel routes that the new version cannot read is found first"
sed 's/^  fib_install:.*/&\n  fib_journal: journal/' "$other" >"$other.relative"
if A -e "@$other.relative" -e ironbgp_restart=true; then fail "a journal in / was accepted"; fi
grep -q 'the FIB journal' "$log" || fail "refused, but not for the relative journal"
[ "$(state)" = "$before" ] || fail "refused the relative journal, but something changed"
ok "a relative path is looked for where the service will look"
capabilities() { on_host 'systemctl show -p AmbientCapabilities ironbgpd'; }
A -e "@$other" -e ironbgp_restart=true || fail "a setup that installs kernel routes"
capabilities | grep -q cap_net_admin || fail "the service may not change kernel routes"
A -e ironbgp_restart=true || fail "going back to the setup"
if capabilities | grep -q cap_net_admin; then fail "it may still change kernel routes"; fi
ok "the service may change kernel routes only with fib_install"
on_host 'rm -r /etc/ironbgpd/tls'

password=$(sed -nE 's/.*md5_password: *"?([^" ]+)"?.*/\1/p' "$setup" | head -1)
[ -n "$password" ] || fail "the setup has no md5_password to look for"
A -vvv --diff -e ironbgp_restart=true -e '{"ironbgp_session_wait": 181}' || fail "the verbose run"
if grep -qF -- "$password" "$log"; then fail "the password is in the output"; fi
ok "the password is not shown, even with -vvv --diff"

before=$(state)
collected=$(mktemp -d)
trap 'rm -rf "$log" "$other" "$other.relative" "$other.home" "$collected"' EXIT
ansible-playbook -i "$inventory" collect.yml -e "@$setup" -e "ironbgp_collect_to=$collected" >"$log" 2>&1 ||
  fail "collect"
grep -q ' items, 0 missing' "$log" || fail "something is missing from a daemon that works"
tar -xzf "$collected"/*.tar.gz -C "$collected"
grep -q 'Established' "$collected"/ironbgpd/peers/*.txt || fail "the sessions are not in it"
grep -q '(hidden)' "$collected/ironbgpd/config/ironbgpd.toml" || fail "the password is not marked as hidden"
if grep -rqF -- "$password" "$collected/ironbgpd" "$log"; then fail "collect copied the password"; fi
[ "$(state)" = "$before" ] || fail "collect changed something"
[ -z "$(on_host 'ls -d /tmp/*.ironbgp-collect 2>/dev/null; true')" ] || fail "collect left something on the host"
ok "collect copies the state without the password, and leaves nothing"
