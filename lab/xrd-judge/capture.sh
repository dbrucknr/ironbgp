#!/bin/sh
# Packet capture of the BGP session (tcp port 179) on the speaker's eth0,
# written to /captures/session.pcap; as ../frr-judge/capture.sh, which
# captures a link of its own. Here the link is the management network, so
# the filter keeps BMP and everything else out. SIGTERM stops tcpdump, which
# then prints its drop counts on stderr; the runner keeps them.
set -eu
mkdir -p /captures
for _ in $(seq 1 300); do
    ip link show eth0 >/dev/null 2>&1 && break
    sleep 0.1
done
ip link show eth0 >/dev/null
tcpdump -n -U -B 65536 -s 0 -i eth0 -w /captures/session.pcap 'tcp port 179' 2>/captures/tcpdump.stderr &
pid=$!
trap 'kill -TERM "$pid"; wait "$pid"; exit 0' TERM
wait "$pid"
echo "capture: tcpdump exited on its own" >&2
exit 1
