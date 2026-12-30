#!/bin/sh
# Addresses eth1, then runs ironbgpd once. Its log goes straight to a file of
# the run directory, so nothing between the daemon and the disk can lose a
# line. It is not started again when it exits: the soak expects one process,
# and a second start would hide the end of the first. The container stays, so
# that what is left can be looked at.
set -eu
# Containerlab starts a container again if it stops; ironbgpd must not be.
if [ -e /logs/process.jsonl ]; then
    exec sleep infinity
fi
for _ in $(seq 1 300); do
    ip link show eth1 >/dev/null 2>&1 && break
    sleep 0.1
done
ip addr replace 198.51.100.2/24 dev eth1
ip -6 addr replace 2001:db8:100::2/64 dev eth1 nodad
ip link set eth1 up
# Only this script needs root. ironbgpd runs as the image's own user (#239),
# with the state it keeps beside its configuration file in /lab.
chown 10179:10179 /lab
export NO_COLOR=1
event() {
    echo "{\"t\": $(date +%s.%N), \"event\": \"$1\", \"status\": $2}" >>/logs/process.jsonl
}
event start null
if [ "${IRONBGP_SOAK_STALL_LOG:-}" = 1 ]; then
    # The log-loss control: a reader that stops reading for a while.
    # The reader reads on only once /logs/resume exists.
    mkfifo /tmp/log
    (head -c 4096; while [ ! -e /logs/resume ]; do sleep 1; done; cat) </tmp/log >>/logs/ironbgpd.log &
    setpriv --reuid=10179 --regid=10179 --clear-groups ironbgpd /lab/ironbgpd.toml >/tmp/log 2>&1 &
else
    setpriv --reuid=10179 --regid=10179 --clear-groups ironbgpd /lab/ironbgpd.toml >>/logs/ironbgpd.log 2>&1 &
fi
pid=$!
echo "$pid" >/tmp/ironbgpd.pid
status=0
wait "$pid" || status=$?
event exit "$status"
exec sleep infinity
