#!/bin/sh
# Runs ironbgpd and starts it again whenever it exits, as
# ../../frr-judge/speaker/entrypoint.sh, so that the restart scenario can stop
# the daemon without losing the container. containerlab gives eth0 its
# addresses (the management network), in the `netns` node's namespace, which
# this container joins. Every start and exit is logged with its time: the
# runner counts starts (`harness.speaker_starts`).
set -eu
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
    echo "xrd-judge: ironbgpd start $n at $(date +%s.%N)"
    setpriv --reuid=10179 --regid=10179 --clear-groups ironbgpd /lab/ironbgpd.toml &
    pid=$!
    echo "$pid" > /tmp/ironbgpd.pid
    status=0
    wait "$pid" || status=$?
    echo "xrd-judge: ironbgpd exit $status at $(date +%s.%N)"
    pid=
    sleep 1
done
