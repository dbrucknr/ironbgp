#!/bin/sh
# Waits for containerlab to attach eth1, addresses it and routes to the
# router's link through `mid`, then runs ironbgpd in the foreground.
set -eu
for _ in $(seq 1 300); do
    ip link show eth1 >/dev/null 2>&1 && break
    sleep 0.1
done
ip addr add 198.51.100.2/24 dev eth1
ip -6 addr add 2001:db8:100::2/64 dev eth1 nodad
ip link set eth1 up
ip route add 203.0.113.0/24 via 198.51.100.1
ip -6 route add 2001:db8:400::/64 via 2001:db8:100::1
# Only this script needs root. ironbgpd runs as the image's own user (#239),
# with the state it keeps beside its configuration file in /lab.
chown 10179:10179 /lab
exec setpriv --reuid=10179 --regid=10179 --clear-groups ironbgpd /lab/ironbgpd.toml
