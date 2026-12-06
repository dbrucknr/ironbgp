#!/bin/sh
# The probe sink: waits for containerlab to attach eth1, addresses it as the
# ceos-block lab's sink, then runs probe.py sink under probe_exporter.py, which
# serves block and unblock latency on :9102 of the management address.
set -eu
for _ in $(seq 1 300); do
    ip link show eth1 >/dev/null 2>&1 && break
    sleep 0.1
done
ip addr replace 203.0.113.10/24 dev eth1
ip addr replace 203.0.113.11/24 dev eth1
ip -6 addr replace 2001:db8:200::10/64 dev eth1 nodad
ip -6 addr replace 2001:db8:200::11/64 dev eth1 nodad
ip link set eth1 up
ip route replace 192.0.2.128/25 via 203.0.113.1
ip -6 route replace 2001:db8:300::/64 via 2001:db8:200::1
exec python3 /lab/probe_exporter.py --probe /lab/probe.py --metrics-port 9102 \
    --pair 203.0.113.10=203.0.113.11 --pair 2001:db8:200::10=2001:db8:200::11
