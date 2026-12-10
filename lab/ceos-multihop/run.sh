#!/usr/bin/env bash
# Runs every case of the ceos-multihop lab (issue #338, ADR-065), one deploy
# each, and judges each by what the router reports.
#
#   lab/ceos-multihop/run.sh <speaker image> <cEOS image> [<out dir>]
#
# Each family is judged on its own. The verdict is `up` when the router
# reports its IPv4 and IPv6 sessions Established at the same time; otherwise
# it names the families that reached Established at any observation within
# the wait: `v4`, `v6`, `both-apart` (each did, never together) or `down`
# (neither did, though the router's BGP answered). A case passes only when the
# verdict is its `expect`, so a negative control (`down`) fails if either
# family comes up even once. `half` is the control for that judgment: it
# enables multihop for IPv4 alone and must come out `v4`, not `down`. A case
# whose deploy or router never answered is a failure, not a pass: a missing
# observation is not a caught control.
#
# Evidence for each case goes to <out dir>/<case>/: the router's neighbor
# detail, the speaker's log, its TCPMinTTLDrop counter and `mid`'s count of
# ICMP Time Exceeded sent.
set -euo pipefail

speaker_image=${1:?speaker image}
router_image=${2:?cEOS image}
out=${3:-${TMPDIR:-/tmp}/ironbgp-lab/ceos-multihop-$(date +%s)}
here=$(cd "$(dirname "$0")" && pwd)
# How long a session may take to come up; a control waits as long.
wait_up=${IRONBGP_LAB_WAIT:-180}

# case  speaker config  router config  expected
cases=(
    "multihop      multihop      multihop up"
    "default       default       multihop down"
    "gtsm          gtsm          gtsm     up"
    "gtsm-one-hop  gtsm-one-hop  gtsm     down"
    "half          half          multihop v4"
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
    # IRONBGP_LAB_CASES="gtsm gtsm-one-hop" runs only those.
    if [ -n "${IRONBGP_LAB_CASES:-}" ] && ! [[ " $IRONBGP_LAB_CASES " == *" $case "* ]]; then
        continue
    fi
    name="ironbgp-multihop-$case-$$"
    dir="$out/$case"
    mkdir -p "$dir"
    echo "== $case (speaker $speaker, router $router): expect $expect"
    (cd "$here" && IRONBGP_LAB_NAME=$name IRONBGP_LAB_CASE=$speaker IRONBGP_LAB_ROUTER_CASE=$router \
        IRONBGP_LAB_SPEAKER_IMAGE=$speaker_image IRONBGP_LAB_ROUTER_IMAGE=$router_image \
        CLAB_LABDIR_BASE="$dir" containerlab deploy -t topology.clab.yml --reconfigure \
        >"$dir/deploy.log" 2>&1) || { echo "   deploy FAILED, see $dir/deploy.log"; status=1; continue; }

    r="clab-$name-router"
    start=$(date +%s)
    seen=""
    verdict=""
    ever_v4=""
    ever_v6=""
    while [ $(( $(date +%s) - start )) -lt "$wait_up" ]; do
        state=$(router_state "$r" || true)
        if [ -n "$state" ]; then
            seen=$state
            read -r s4 s6 <<<"$state"
            [ "$s4" = Established ] && ever_v4=yes
            [ "$s6" = Established ] && ever_v6=yes
            if [ "$s4" = Established ] && [ "$s6" = Established ]; then
                verdict=up
                break
            fi
        fi
        sleep 5
    done
    if [ -z "$verdict" ] && [ -n "$seen" ]; then
        case "$ever_v4/$ever_v6" in
            yes/yes) verdict=both-apart ;;
            yes/) verdict=v4 ;;
            /yes) verdict=v6 ;;
            *) verdict=down ;;
        esac
    fi
    echo "   router: last ${seen:-no answer} after $(( $(date +%s) - start )) s;" \
        "Established at some point: v4 ${ever_v4:-no}, v6 ${ever_v6:-no}"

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
    (cd "$here" && IRONBGP_LAB_NAME=$name IRONBGP_LAB_CASE=$speaker IRONBGP_LAB_ROUTER_CASE=$router \
        CLAB_LABDIR_BASE="$dir" containerlab destroy -t topology.clab.yml --cleanup \
        >"$dir/destroy.log" 2>&1) || echo "   destroy failed, see $dir/destroy.log"
done

echo "evidence: $out"
exit $status
