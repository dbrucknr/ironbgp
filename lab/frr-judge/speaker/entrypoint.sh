#!/bin/sh
# Addresses eth1, then runs ironbgpd and starts it again whenever it exits,
# so that the judge's restart scenario can stop the daemon (SIGTERM or
# SIGKILL) without losing the container and its link. Every start and exit
# is logged with its time: the runner counts starts, and a start it did not
# ask for fails the run (`harness.speaker_starts`), so this loop cannot hide
# a crash.
set -eu
for _ in $(seq 1 300); do
    ip link show eth1 >/dev/null 2>&1 && break
    sleep 0.1
done
# `replace`, not `add`: eth1 belongs to the `netns` node's namespace, which
# outlives this container, so a container created again after `host-loss`
# finds the addresses already there, as a rebooted host applies its
# configuration again.
ip addr replace 198.51.100.2/24 dev eth1
ip -6 addr replace 2001:db8:100::2/64 dev eth1 nodad
ip link set eth1 up
# The state directory of --graceful-restart's restart marker (#531): a
# directory of the run on the host (the topology's IRONBGP_LAB_SPEAKER_STATE),
# so it outlives every restart of ironbgpd and the container itself. Writable
# for ironbgpd's user, and still owned by whoever runs the lab.
mkdir -p /var/lib/ironbgpd
chmod 0777 /var/lib/ironbgpd
# Only this script needs root. ironbgpd runs as the image's own user (#239),
# with the state it keeps beside its configuration file in /lab.
chown 10179:10179 /lab
pid=
trap 'if [ -n "$pid" ]; then kill -TERM "$pid" 2>/dev/null || true; wait "$pid" || true; fi; exit 0' TERM INT
n=0
while :; do
    n=$((n + 1))
    echo "frr-judge: ironbgpd start $n at $(date +%s.%N)"
    setpriv --reuid=10179 --regid=10179 --clear-groups ironbgpd /lab/ironbgpd.toml &
    pid=$!
    # The image has no procps (pkill, pidof): the runner signals this pid.
    echo "$pid" > /tmp/ironbgpd.pid
    status=0
    wait "$pid" || status=$?
    echo "frr-judge: ironbgpd exit $status at $(date +%s.%N)"
    pid=
    sleep 1
done
