#!/bin/sh
# The HEALTHCHECK of the published ironbgpd image (Dockerfile.ironbgpd).
#
# IRONBGP_HEALTHCHECK chooses what healthy means:
#
# - `live` (the default): the daemon has started and answers. A daemon that is
#   not ready (no RPKI data, say, or a busy event loop) is healthy, and the
#   output says why it is not ready.
# - `ready`: the daemon is also ready, as /readyz defines it. Degraded is ready.
#
# `live` is the default because of what may act on the verdict. Docker itself and
# Compose only mark the container, but Docker Swarm, and some tools that watch
# for unhealthy containers, replace or restart it. A restart drops every session
# and withdraws every originated route, which not being ready seldom deserves.
#
# How it asks:
#
# - With a health listener on IRONBGP_HEALTH_PORT, GET /livez. Its body is the
#   same report as /readyz's, reasons included, so one request serves both.
# - Without one (`health_port` is off by default), `live` needs the management API
#   to answer a new connection. Its port is IRONBGP_GRPC_PORT; unset, it is
#   ironbgpd's default `grpc_port`, 50051, or 51200, which this image documented
#   before (#516). `ready` cannot be told without a health listener, and fails.
#
# Every wait is bounded by `timeout`, 2 s in all, within the HEALTHCHECK's 3 s:
# past that Docker kills the check and its output is lost. Docker keeps the first
# 4096 bytes of output.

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

# Prints the reason codes in the `not_ready` list of the report $1, separated by
# commas; nothing if there is no such list. A quote inside a JSON string is
# escaped, so no `detail` can look like a key here.
not_ready_reasons() {
    case $1 in *'"not_ready":['*) ;; *) return ;; esac
    list=${1#*'"not_ready":['}
    list=${list%%'"degraded":['*}
    printf '%s' "$list" | grep -o '"reason":"[^"]*"' | cut -d '"' -f 4 \
        | paste -s -d , - | sed 's/,/, /g' | cut -c 1-1000
}

mode=${IRONBGP_HEALTHCHECK-live}
case $mode in
    live | ready) ;;
    *)
        printf 'IRONBGP_HEALTHCHECK must be "live" or "ready", not "%.100s"\n' "$mode"
        exit 1
        ;;
esac

host=$(listener "$IRONBGP_HEALTH_PORT")
if [ -n "$host" ]; then
    answer=$(printf 'GET /livez HTTP/1.0\r\n\r\n' | timeout 2 nc "$host" "$IRONBGP_HEALTH_PORT")
    case $answer in
        *'"reason":"starting"'*)
            echo "unhealthy: ironbgpd is starting"
            exit 1
            ;;
        'HTTP/1.1 200 '*'"ready":true'*) exit 0 ;;
        'HTTP/1.1 200 '*) ;;
        *)
            echo "unhealthy: /livez on port $IRONBGP_HEALTH_PORT did not answer 200"
            exit 1
            ;;
    esac
    reasons=$(not_ready_reasons "$answer")
    : "${reasons:=the reasons could not be read}"
    if [ "$mode" = ready ]; then
        echo "unhealthy, not ready: $reasons"
        exit 1
    fi
    echo "healthy, but not ready: $reasons"
    exit 0
fi

if [ "$mode" = ready ]; then
    echo "unhealthy: IRONBGP_HEALTHCHECK=ready needs a health listener, and none is on" \
        "port $IRONBGP_HEALTH_PORT: set health_port = $IRONBGP_HEALTH_PORT"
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
        | timeout 1 nc -W 1 "$host" "$port" | wc -c)
    [ "$answered" -gt 0 ] && exit 0
done
echo "unhealthy: no answer from the management API on port ${IRONBGP_GRPC_PORT:-50051 or 51200}:" \
    "set IRONBGP_GRPC_PORT to grpc_port, or health_port to $IRONBGP_HEALTH_PORT"
exit 1
