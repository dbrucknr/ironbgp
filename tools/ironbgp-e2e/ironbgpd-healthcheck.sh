#!/bin/sh
# The HEALTHCHECK of the published ironbgpd image (Dockerfile.ironbgpd).
#
# Healthy means that the daemon has started and answers. It does not mean
# ready: an orchestrator may replace an unhealthy container, and a restart drops
# every session and withdraws every originated route. A daemon that is not ready
# (no RPKI data, say, or a busy event loop) is for an alert on /readyz or
# `ironbgpd_health_ready`, not for a restart.
#
# - With a health listener on IRONBGP_HEALTH_PORT, /livez must answer 200, and
#   not give `starting` as a reason.
# - Without one (`health_port` is off by default), the management API must
#   answer a new connection. Its port is IRONBGP_GRPC_PORT; unset, it is
#   ironbgpd's default `grpc_port`, 50051, or 51200, which this image documented
#   before (#516).

# Prints the address to reach the listener on port $1 at; nothing without one.
#
# `ss` sees a listener without connecting, so a daemon too stuck to answer is
# not mistaken for one with no listener. The address matters because
# `health_address` and `[daemon.management] address` may be any address of the
# container. A wildcard is asked over loopback of its family: `0.0.0.0` and the
# dual-stack `*` at 127.0.0.1, an IPv6-only `::` at ::1.
listener() {
    address=$(ss -Hltn "sport = :$1" | awk 'NR == 1 { print $4 }')
    host=$(printf '%s' "${address%:*}" | tr -d '[]')
    case $host in
        '*' | 0.0.0.0) echo 127.0.0.1 ;;
        ::) echo ::1 ;;
        *) printf '%s' "$host" ;;
    esac
}

host=$(listener "$IRONBGP_HEALTH_PORT")
if [ -n "$host" ]; then
    answer=$(printf 'GET /livez HTTP/1.0\r\n\r\n' | nc -w 2 "$host" "$IRONBGP_HEALTH_PORT")
    case $answer in
        *'"reason":"starting"'*)
            echo "ironbgpd is starting"
            exit 1
            ;;
        'HTTP/1.1 200 '*) exit 0 ;;
    esac
    echo "/livez on port $IRONBGP_HEALTH_PORT did not answer 200"
    exit 1
fi

# An HTTP/2 client's opening: the connection preface and an empty SETTINGS frame
# (RFC 9113 section 3.4). The server answers with its own SETTINGS or, with mutual
# TLS, with a TLS alert. Either way the daemon itself has served the connection,
# which a listening socket alone does not show. `-W 1` ends at the first answer.
for port in ${IRONBGP_GRPC_PORT:-50051 51200}; do
    host=$(listener "$port")
    [ -n "$host" ] || continue
    answered=$(printf 'PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\000\000\000\004\000\000\000\000\000' \
        | nc -w 2 -W 1 "$host" "$port" | wc -c)
    [ "$answered" -gt 0 ] && exit 0
done
echo "no answer from the management API on port ${IRONBGP_GRPC_PORT:-50051 or 51200}:" \
    "set IRONBGP_GRPC_PORT to grpc_port, or health_port to $IRONBGP_HEALTH_PORT"
exit 1
