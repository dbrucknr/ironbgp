#!/usr/bin/env bash
# Runs every case of the ceos-multihop lab (issue #338, ADR-065), one deploy
# each, and judges each by what the router reports.
#
#   lab/ceos-multihop/run.sh <speaker image> <cEOS image> [<out dir>]
#
# A case passes when the router's IPv4 and IPv6 sessions are both Established
# (`expect = up`) or, for a negative control, when the router's BGP is running
# and neither session reaches Established within the wait (`expect = down`).
# A control whose deploy or router never came up is a failure, not a pass: a
# missing observation is not a caught control.
#
# Evidence for each case goes to <out dir>/<case>/: the router's neighbor
# detail, the speaker's log, its TCPMinTTLDrop counter and `mid`'s count of
# ICMP Time Exceeded sent.
set -euo pipefail

speaker_image=${1:?speaker image}
router_image=${2:?cEOS image}
out=${3:-${TMPDIR:-/tmp}/pathvector-lab/ceos-multihop-$(date +%s)}
here=$(cd "$(dirname "$0")" && pwd)
# How long a session may take to come up; a control waits as long.
wait_up=${PV_LAB_WAIT:-180}

# case  speaker config  router config  expected
cases=(
    "multihop      multihop      multihop up"
    "default       default       multihop down"
    "gtsm          gtsm          gtsm     up"
    "gtsm-one-hop  gtsm-one-hop  gtsm     down"
)

mkdir -p "$out"
status=0

router_state() {
    # Prints "<v4 state> <v6 state>", or nothing if the router's BGP cannot
    # be asked yet.
    local r=$1 v4 v6
    v4=$(docker exec "$r" Cli -p 15 -c "show ip bgp neighbors 198.51.100.2" 2>/dev/null |
        sed -n 's/.*BGP state is \([A-Za-z]*\).*/\1/p' | head -1) || true
    v6=$(docker exec "$r" Cli -p 15 -c "show ipv6 bgp peers 2001:db8:100::2" 2>/dev/null |
        sed -n 's/.*BGP state is \([A-Za-z]*\).*/\1/p' | head -1) || true
    [ -n "$v4" ] && [ -n "$v6" ] && echo "$v4 $v6"
}

for line in "${cases[@]}"; do
    read -r case speaker router expect <<<"$line"
    # PV_LAB_CASES="gtsm gtsm-one-hop" runs only those.
    if [ -n "${PV_LAB_CASES:-}" ] && ! [[ " $PV_LAB_CASES " == *" $case "* ]]; then
        continue
    fi
    name="pvmh-$case-$$"
    dir="$out/$case"
    mkdir -p "$dir"
    echo "== $case (speaker $speaker, router $router): expect $expect"
    (cd "$here" && PV_LAB_NAME=$name PV_LAB_CASE=$speaker PV_LAB_ROUTER_CASE=$router \
        PV_LAB_SPEAKER_IMAGE=$speaker_image PV_LAB_ROUTER_IMAGE=$router_image \
        CLAB_LABDIR_BASE="$dir" containerlab deploy -t topology.clab.yml --reconfigure \
        >"$dir/deploy.log" 2>&1) || { echo "   deploy FAILED, see $dir/deploy.log"; status=1; continue; }

    r="clab-$name-router"
    start=$(date +%s)
    seen=""
    verdict=""
    while [ $(( $(date +%s) - start )) -lt "$wait_up" ]; do
        state=$(router_state "$r" || true)
        [ -n "$state" ] && seen=$state
        if [ "$state" = "Established Established" ]; then
            verdict=up
            break
        fi
        sleep 5
    done
    [ -z "$verdict" ] && [ -n "$seen" ] && verdict=down
    echo "   router: ${seen:-no answer} after $(( $(date +%s) - start )) s"

    docker exec "$r" Cli -p 15 -c "show ip bgp neighbors 198.51.100.2" >"$dir/router-v4.txt" 2>&1 || true
    docker exec "$r" Cli -p 15 -c "show ipv6 bgp peers 2001:db8:100::2" >"$dir/router-v6.txt" 2>&1 || true
    docker logs "clab-$name-speaker" >"$dir/speaker.log" 2>&1 || true
    docker exec "clab-$name-speaker" cat /proc/net/netstat >"$dir/speaker-netstat.txt" 2>&1 || true
    docker exec "clab-$name-mid" cat /proc/net/snmp >"$dir/mid-snmp.txt" 2>&1 || true
    docker exec "clab-$name-mid" cat /proc/net/snmp6 >"$dir/mid-snmp6.txt" 2>&1 || true

    if [ -z "$verdict" ]; then
        echo "   FAIL: the router never answered; nothing was observed"
        status=1
    elif [ "$verdict" = "$expect" ]; then
        echo "   pass ($verdict)"
    else
        echo "   FAIL: $verdict"
        status=1
    fi
    (cd "$here" && PV_LAB_NAME=$name PV_LAB_CASE=$speaker PV_LAB_ROUTER_CASE=$router \
        CLAB_LABDIR_BASE="$dir" containerlab destroy -t topology.clab.yml --cleanup \
        >"$dir/destroy.log" 2>&1) || echo "   destroy failed, see $dir/destroy.log"
done

echo "evidence: $out"
exit $status
