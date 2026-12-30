#!/bin/sh
# Every packet of the BGP session, and a mark once a second, at the router's
# interface to the speaker. The whole run is one file (README.md, "Disk").
# tcpdump stops on SIGTERM and then prints its drop counts, which are judged.
# The container stays: started again, it would overwrite the capture.
set -eu
if [ ! -e /capture/session.pcap ]; then
    for _ in $(seq 1 300); do
        ip link show eth1 >/dev/null 2>&1 && break
        sleep 0.1
    done
    tcpdump -n -U -B 65536 -s 0 -i eth1 -w /capture/session.pcap \
        'ip and (tcp port 179 or udp dst port 9009)' \
        2>/capture/tcpdump.stderr || true
fi
exec sleep infinity
