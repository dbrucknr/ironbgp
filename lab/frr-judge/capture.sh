#!/bin/sh
# Packet capture of the router's link to the speaker (eth1), written to
# /captures/session.pcap. Runs in the router's network namespace. A 64 MiB
# kernel buffer keeps a full-table burst from being dropped; the judge still
# checks the capture for lost segments rather than trusting the buffer.
# SIGTERM stops tcpdump, which then prints its drop counts on stderr; the
# runner keeps them. Exits non-zero if eth1 never appears or tcpdump exits
# on its own, so the runner can tell a dead capture from a quiet link.
set -eu
mkdir -p /captures
for _ in $(seq 1 300); do
    ip link show eth1 >/dev/null 2>&1 && break
    sleep 0.1
done
ip link show eth1 >/dev/null
tcpdump -n -U -B 65536 -s 0 -i eth1 -w /captures/session.pcap 2>/captures/tcpdump.stderr &
pid=$!
trap 'kill -TERM "$pid"; wait "$pid"; exit 0' TERM
wait "$pid"
echo "capture: tcpdump exited on its own" >&2
exit 1
