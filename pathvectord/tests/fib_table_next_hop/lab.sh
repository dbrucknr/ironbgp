#!/usr/bin/env bash
# Next-hop resolution and the tables of `[daemon] fib_table` / `next_hop_table`
# (issues #186, #299, #300).
#
# Runs pathvectord between two BIRD route sources and two BIRD observers, each
# in its own network namespace, once per scenario, and records what
# is selected, advertised and installed. See README.md for the topology, the
# next-hop classes and how to read the results.
#
# Needs root on Linux (CAP_NET_ADMIN and CAP_SYS_ADMIN), iproute2 and BIRD 2.
# Every route it adds lives in a namespace it creates and deletes; it never
# touches the tables of the namespace it is started from.
#
# Environment:
#   PATHVECTORD  daemon binary   (default: pathvectord on PATH)
#   PATHVECTOR   CLI binary      (default: pathvector on PATH)
#   OUT          results folder  (default: a new temporary folder)
#   SCENARIOS    subset to run   (default: all of them, see ALL_SCENARIOS)
#
# Exit status: 0 results equal baseline.tsv; 1 they differ; 2 an invariant or a
# harness check failed.

set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
PATHVECTORD=${PATHVECTORD:-pathvectord}
PATHVECTOR=${PATHVECTOR:-pathvector}
OUT=${OUT:-$(mktemp -d)}
ALL_SCENARIOS="default split empty covering all defaultroute refused"
SCENARIOS=${SCENARIOS:-$ALL_SCENARIOS}

TAG="pv186-$$"
DUT="$TAG-dut"
SRC_E="$TAG-se" # eBGP source,   AS 65002, link 1
SRC_I="$TAG-si" # iBGP source,   AS 65001, link 2
OBS_E="$TAG-oe" # eBGP observer, AS 65003, link 3
OBS_I="$TAG-oi" # iBGP observer, AS 65001, link 4
NAMESPACES=("$DUT" "$SRC_E" "$SRC_I" "$OBS_E" "$OBS_I")
WORK=$(mktemp -d)
RESULTS="$OUT/results.tsv"
FAILED=0
mkdir -p "$OUT"

cleanup() {
    local ns
    for ns in "${NAMESPACES[@]}"; do
        ip netns pids "$ns" 2>/dev/null | xargs -r kill 2>/dev/null || true
    done
    sleep 0.5
    for ns in "${NAMESPACES[@]}"; do
        ip netns pids "$ns" 2>/dev/null | xargs -r kill -9 2>/dev/null || true
        ip netns del "$ns" 2>/dev/null || true
    done
}
trap 'cleanup; rm -rf "$WORK"' EXIT

fail() {
    echo "FAIL: $*" >&2
    FAILED=1
}

dut() { ip netns exec "$DUT" "$@"; }
cli() { dut "$PATHVECTOR" "$@"; }
birdctl() { ip netns exec "$1" birdc -s "$WORK/$1.ctl" "${@:2}"; }

# ── Next-hop classes ─────────────────────────────────────────────────────────
#
# class     index  how the daemon's host can reach the next hop
# conn        1    the source's address on a connected link
# static      2    static route in main
# ospf        3    route in main installed by another protocol (proto ospf)
# t100        4    route in table 100 only
# bgp         5    route in main tagged proto bgp
# bh          6    blackhole in main beneath a unicast route
# none        7    no route in any table
# mainonly    8    static route in main, never copied to table 100
# own         9    the daemon's own loopback address (originated only)
# self       10    inside the announced prefix itself (IPv4, eBGP only)
# peerdef    11    whatever next hop BIRD picks itself (IPv6, received only)
# linklocal  12    BIRD's own global and link-local pair, on a second eBGP
#                  session over IPv6 transport (IPv6, eBGP only)
declare -A IDX=([conn]=1 [static]=2 [ospf]=3 [t100]=4 [bgp]=5 [bh]=6 [none]=7
    [mainonly]=8 [own]=9 [self]=10 [peerdef]=11
    [linklocal]=12)

COMMON=(conn static ospf t100 bgp bh none mainonly)

classes() { # source family
    local list=("${COMMON[@]}")
    [[ $1 == orig ]] && list+=(own)
    [[ $1 == ebgp && $2 == v4 ]] && list+=(self)
    [[ $1 != orig && $2 == v6 ]] && list+=(peerdef)
    [[ $1 == ebgp && $2 == v6 ]] && list+=(linklocal)
    echo "${list[@]}"
}

prefix() { # source family class
    local i=${IDX[$3]}
    if [[ $3 == self ]]; then
        echo "198.18.10.0/24"
    elif [[ $2 == v4 ]]; then
        local o
        case $1 in orig) o=64 ;; ebgp) o=65 ;; ibgp) o=66 ;; esac
        echo "100.$o.$i.0/24"
    else
        local o
        case $1 in orig) o=a ;; ebgp) o=e ;; ibgp) o=b ;; esac
        printf '2001:db8:%s%03d::/48\n' "$o" "$i"
    fi
}

next_hop() { # source family class
    local link=1
    [[ $1 == ibgp ]] && link=2
    if [[ $2 == v4 ]]; then
        case $3 in
        conn) echo "10.$link.0.2" ;;
        static) echo 192.0.2.10 ;;
        ospf) echo 198.18.3.10 ;;
        t100) echo 198.18.4.10 ;;
        bgp) echo 198.18.5.10 ;;
        bh) echo 198.18.6.10 ;;
        none) echo 203.0.113.10 ;;
        mainonly) echo 198.18.8.10 ;;
        own) echo 10.255.0.1 ;;
        self) echo 198.18.10.10 ;;
        esac
    else
        case $3 in
        conn) echo "fd00:$link::2" ;;
        static) echo fd00:c2::10 ;;
        ospf) echo fd00:c3::10 ;;
        t100) echo fd00:c4::10 ;;
        bgp) echo fd00:c5::10 ;;
        bh) echo fd00:c6::10 ;;
        none) echo fd00:c7::10 ;;
        mainonly) echo fd00:c8::10 ;;
        own) echo fd00:255::1 ;;
        peerdef | linklocal) echo "" ;;
        esac
    fi
}

# ── Topology ─────────────────────────────────────────────────────────────────

setup_topology() {
    local ns
    for ns in "${NAMESPACES[@]}"; do
        ip netns add "$ns"
        ip netns exec "$ns" sysctl -qw net.ipv6.conf.all.disable_ipv6=0 \
            net.ipv6.conf.default.disable_ipv6=0 net.ipv6.conf.default.accept_dad=0
        ip -n "$ns" link set lo up
    done
    local link=1
    for ns in "$SRC_E" "$SRC_I" "$OBS_E" "$OBS_I"; do
        ip -n "$DUT" link add "link$link" type veth peer name eth0 netns "$ns"
        ip -n "$DUT" addr add "10.$link.0.1/24" dev "link$link"
        ip -n "$DUT" addr add "fd00:$link::1/64" dev "link$link" nodad
        ip -n "$ns" addr add "10.$link.0.2/24" dev eth0
        ip -n "$ns" addr add "fd00:$link::2/64" dev eth0 nodad
        ip -n "$DUT" link set "link$link" up
        ip -n "$ns" link set eth0 up
        link=$((link + 1))
    done
    ip -n "$DUT" addr add 10.255.0.1/32 dev lo
    ip -n "$DUT" addr add fd00:255::1/128 dev lo nodad
    # No default route in any namespace, so "no route" really means none.
}

setup_dut_routes() { # scenario
    local via4=10.1.0.2 via6=fd00:1::2
    local r="ip -n $DUT route add"
    # main
    $r 192.0.2.0/24 via $via4
    $r 198.18.3.0/24 via $via4 proto ospf
    $r 198.18.5.0/24 via $via4 proto bgp
    $r 198.18.6.0/24 via $via4
    $r blackhole 198.18.6.10/32
    $r 198.18.8.0/24 via $via4
    $r 198.18.10.0/23 via $via4
    $r fd00:c2::/64 via $via6
    $r fd00:c3::/64 via $via6 proto ospf
    $r fd00:c5::/64 via $via6 proto bgp
    $r fd00:c6::/64 via $via6
    $r blackhole fd00:c6::10/128
    $r fd00:c8::/64 via $via6
    case $1 in
    default)
        # fib_table is main; table 100 exists but is not the daemon's.
        $r 198.18.4.0/24 via $via4 table 100
        $r fd00:c4::/64 via $via6 table 100
        ;;
    split | empty | all | refused) ;;
    defaultroute)
        $r default via $via4
        $r default via $via6
        ;;
    covering)
        $r 10.1.0.0/24 dev link1 table 100
        $r 10.2.0.0/24 dev link2 table 100
        $r fd00:1::/64 dev link1 table 100
        $r fd00:2::/64 dev link2 table 100
        $r 192.0.2.0/24 via $via4 dev link1 onlink table 100
        $r 198.18.3.0/24 via $via4 dev link1 onlink table 100 proto ospf
        $r 198.18.4.0/24 via $via4 dev link1 onlink table 100
        $r 198.18.6.0/24 via $via4 dev link1 onlink table 100
        $r 198.18.10.0/23 via $via4 dev link1 onlink table 100
        $r fd00:c2::/64 via $via6 table 100
        $r fd00:c3::/64 via $via6 table 100 proto ospf
        $r fd00:c4::/64 via $via6 table 100
        $r fd00:c6::/64 via $via6 table 100
        ;;
    esac
}

# ── Configuration ────────────────────────────────────────────────────────────

source_config() { # namespace source asn link
    local ns=$1 src=$2 asn=$3 link=$4 family class p nh
    cat >"$WORK/$ns.conf" <<EOF
router id 10.$link.0.2;
log "$WORK/$ns.log" all;
protocol device {}
EOF
    for family in v4 v6; do
        local af=ipv4
        [[ $family == v6 ]] && af=ipv6
        {
            echo "protocol static s_$family {"
            echo "  $af;"
            for class in $(classes "$src" $family); do
                echo "  route $(prefix "$src" $family "$class") blackhole;"
            done
            echo "}"
            echo "filter nh_$family {"
            echo "  if source != RTS_STATIC then reject;"
            # That route is exported on the IPv6 session only.
            [[ $src == ebgp && $family == v6 ]] &&
                echo "  if net = $(prefix ebgp v6 linklocal) then reject;"
            for class in $(classes "$src" $family); do
                p=$(prefix "$src" $family "$class")
                nh=$(next_hop "$src" $family "$class")
                [[ -n $nh ]] && echo "  if net = $p then bgp_next_hop = $nh;"
            done
            echo "  accept;"
            echo "}"
        } >>"$WORK/$ns.conf"
    done
    cat >>"$WORK/$ns.conf" <<EOF
protocol bgp dut {
  local 10.$link.0.2 as $asn;
  neighbor 10.$link.0.1 as 65001;
  passive on;
  error wait time 1, 2;
  ipv4 { import none; export filter nh_v4; };
  ipv6 { import none; export filter nh_v6; };
}
EOF
    [[ $src == ebgp ]] || return 0
    cat >>"$WORK/$ns.conf" <<EOF
protocol bgp dut6 {
  local fd00:$link::2 as $asn;
  neighbor fd00:$link::1 as 65001;
  passive on;
  error wait time 1, 2;
  ipv6 { import none; export where net = $(prefix ebgp v6 linklocal); };
}
EOF
}

observer_config() { # namespace asn link
    cat >"$WORK/$1.conf" <<EOF
router id 10.$3.0.2;
log "$WORK/$1.log" all;
protocol device {}
protocol direct { ipv4; ipv6; }
protocol bgp dut {
  local 10.$3.0.2 as $2;
  neighbor 10.$3.0.1 as 65001;
  passive on;
  error wait time 1, 2;
  ipv4 { import all; export none; };
  ipv6 { import all; export none; };
}
EOF
}

dut_config() { # fib_table [next_hop_table]
    mkdir -p "$WORK/journal"
    cat >"$WORK/pathvectord.toml" <<EOF
[daemon]
health_port = 9100
fib_journal = "$WORK/journal/routes"
local_as = 65001
bgp_id = "10.255.0.1"
grpc_port = 50051
bgp_port = 179
local_ipv6 = "fd00:3::1"
fib_table = $1
${2:+next_hop_table = $2}
EOF
    local link asn direction
    for link in 1 2 3 4; do
        case $link in 1) asn=65002 ;; 3) asn=65003 ;; *) asn=65001 ;; esac
        if ((link <= 2)); then
            direction='import_default = "accept"
import_default_v6 = "accept"
export_default = "reject"'
        else
            direction='import_default = "reject"
import_default_v6 = "reject"
export_default = "accept"'
        fi
        cat >>"$WORK/pathvectord.toml" <<EOF

[[peers]]
address = "10.$link.0.2"
remote_as = $asn
$direction
EOF
    done
    cat >>"$WORK/pathvectord.toml" <<EOF

[[peers]]
address = "fd00:1::2"
remote_as = 65002
import_default = "accept"
import_default_v6 = "accept"
export_default = "reject"
EOF
}

# ── Observation ──────────────────────────────────────────────────────────────

wait_established() {
    local ns tries
    for ns in "$SRC_E" "$SRC_I" "$OBS_E" "$OBS_I"; do
        for ((tries = 0; ; tries++)); do
            birdctl "$ns" show protocols dut 2>/dev/null | grep -q Established && break
            if ((tries > 180)); then
                fail "session with $ns did not establish"
                return 1
            fi
            sleep 0.5
        done
    done
    for ((tries = 0; ; tries++)); do
        birdctl "$SRC_E" show protocols dut6 2>/dev/null | grep -q Established && break
        if ((tries > 180)); then
            fail "IPv6 session with $SRC_E did not establish"
            return 1
        fi
        sleep 0.5
    done
}

# Most rows record that something is absent, which is evidence only if the
# question was answered. Every query behind a row therefore returns non-zero
# when it fails, and its caller gives up instead of writing the row.
unobserved() {
    echo "FAIL: could not observe: $*" >&2
    return 1
}

daemon_routes() {
    cli route list || unobserved "the daemon's best routes"
}

# An observer whose session is down holds no routes and says so successfully.
observer_routes() { # namespace
    local protocol routes
    protocol=$(birdctl "$1" show protocols dut) || { unobserved "$1's session"; return 1; }
    grep -q Established <<<"$protocol" || { unobserved "$1 is not established"; return 1; }
    routes=$(birdctl "$1" show route) || { unobserved "$1's routes"; return 1; }
    grep -q '^BIRD ' <<<"$routes" || { unobserved "$1 did not answer"; return 1; }
    printf '%s\n' "$routes"
}

installed_tables() { # prefix
    local v4 v6 tables
    v4=$(dut ip -4 route show table all proto bgp) || { unobserved "IPv4 routes"; return 1; }
    v6=$(dut ip -6 route show table all proto bgp) || { unobserved "IPv6 routes"; return 1; }
    tables=$(printf '%s\n%s\n' "$v4" "$v6" |
        awk -v p="$1" '$1 == p || ($1 == "blackhole" && $2 == p) {
            t = "main"; for (i = 1; i < NF; i++) if ($i == "table") t = $(i + 1); print t }' |
        sort -u | paste -sd, -) || { unobserved "installed tables of $1"; return 1; }
    echo "${tables:--}"
}

# One row per originated or received prefix:
# scenario  source  family  class  selected  to_ebgp  to_ibgp  installed_in
observe() { # scenario
    local scenario=$1 best oe oi source family class p sel e i installed
    best=$(daemon_routes) || return 1
    oe=$(observer_routes "$OBS_E") || return 1
    oi=$(observer_routes "$OBS_I") || return 1
    for source in orig ebgp ibgp; do
        for family in v4 v6; do
            for class in $(classes $source $family); do
                [[ $scenario != default && $scenario != covering ]] &&
                    [[ $class == t100 ]] && continue
                p=$(prefix $source $family "$class")
                sel=no e=no i=no
                grep -qF -- "$p" <<<"$best" && sel=yes
                grep -q -- "^$p " <<<"$oe" && e=yes
                grep -q -- "^$p " <<<"$oi" && i=yes
                # Learned over iBGP and this speaker is no route reflector.
                [[ $source == ibgp ]] && i=n/a
                installed=$(installed_tables "$p") || return 1
                printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$scenario" $source $family \
                    "$class" $sel $e $i "$installed"
            done
        done
    done
}

snapshot_evidence() { # directory
    mkdir -p "$1"
    {
        for t in main 100; do
            echo "== ip -4 route show table $t"
            dut ip -4 route show table $t 2>&1 || true
            echo "== ip -6 route show table $t"
            dut ip -6 route show table $t 2>&1 || true
        done
    } >"$1/dut-routes.txt"
    cli peer list >"$1/dut-peers.txt" 2>&1 || true
    cli route list >"$1/dut-best.txt" 2>&1 || true
    cli route list-originated >"$1/dut-originated.txt" 2>&1 || true
    birdctl "$OBS_E" show route all >"$1/obs-ebgp.txt" 2>&1 || true
    birdctl "$OBS_I" show route all >"$1/obs-ibgp.txt" 2>&1 || true
    birdctl "$SRC_E" show route export dut all >"$1/src-ebgp.txt" 2>&1 || true
    birdctl "$SRC_I" show route export dut all >"$1/src-ibgp.txt" 2>&1 || true
}

# A source that exported fewer routes than expected, or a daemon that received
# fewer, would make "not advertised" mean nothing.
check_received() { # scenario
    local ns src link expected got
    for src in ebgp ibgp; do
        if [[ $src == ebgp ]]; then ns=$SRC_E link=1; else ns=$SRC_I link=2; fi
        expected=$(($(classes $src v4 | wc -w) + $(classes $src v6 | wc -w)))
        # The linklocal route arrives on the IPv6 session instead.
        if [[ $src == ebgp ]]; then
            expected=$((expected - 1))
            got=$(cli peer get fd00:1::2 | awk '$1 == "Received:" { print $2 }' || true)
            [[ $got == 1 ]] ||
                fail "$1: daemon holds ${got:-?} routes from the IPv6 session, expected 1"
        fi
        got=$(cli peer get 10.$link.0.2 | awk '$1 == "Received:" { print $2 }' || true)
        [[ $got == "$expected" ]] ||
            fail "$1: daemon holds ${got:-?} routes from the $src source, expected $expected"
    done
}

# The gateway and interface of the installed route for a prefix.
installed_via() { # family prefix
    dut ip "-$1" route show table all exact "$2" proto bgp |
        awk '{ for (i = 1; i < NF; i++) {
                 if ($i == "via") v = $(i + 1)
                 if ($i == "dev") d = $(i + 1) }
               print v, d }'
}

expect_via() { # family prefix "gateway interface" step
    local got tries
    for ((tries = 0; tries < 20; tries++)); do
        got=$(installed_via "$1" "$2")
        [[ $got == "$3" ]] && return 0
        sleep 0.25
    done
    fail "$4: $2 is installed via '${got:-nothing}', expected '$3'"
}

# RFC 4271 §5.1.3: the installed next hop is the one the route resolving
# NEXT_HOP names; §9.1.2: it follows a change of that route, with NEXT_HOP and
# the best path unchanged.
check_gateways() {
    local p4 p6
    p4=$(prefix ebgp v4 static)
    p6=$(prefix ebgp v6 static)
    expect_via 4 "$p4" "10.1.0.2 link1" resolved
    expect_via 6 "$p6" "fd00:1::2 link1" resolved
    ip -n "$DUT" route replace 192.0.2.0/24 via 10.2.0.2
    ip -n "$DUT" route replace fd00:c2::/64 via fd00:2::2
    expect_via 4 "$p4" "10.2.0.2 link2" moved
    expect_via 6 "$p6" "fd00:2::2 link2" moved
    ip -n "$DUT" route replace 192.0.2.0/24 via 10.1.0.2
    ip -n "$DUT" route replace fd00:c2::/64 via fd00:1::2
    expect_via 4 "$p4" "10.1.0.2 link1" restored
    expect_via 6 "$p6" "fd00:1::2 link1" restored
}

start_daemon() {
    RUST_LOG=info ip netns exec "$DUT" "$PATHVECTORD" "$WORK/pathvectord.toml" \
        >>"$WORK/pathvectord.log" 2>&1 &
    DAEMON=$!
}

# The routes for exactly this prefix, one line each: "protocol gateway".
holders() { # family prefix
    dut ip "-$1" route show table main exact "$2" |
        awk '{ p = "-"; v = "-"
               for (i = 1; i < NF; i++) { if ($i == "proto") p = $(i + 1); if ($i == "via") v = $(i + 1) }
               print p, v }'
}

expect_holders() { # family prefix expected step seconds
    local got tries
    for ((tries = 0; tries < $5 * 4; tries++)); do
        got=$(holders "$1" "$2")
        [[ $got == "$3" ]] && return 0
        sleep 0.25
    done
    fail "$4: $2 is held by '${got:-nothing}', expected '$3'"
}

# The daemon changes only routes it added (RFC 4271 §3.2 leaves overriding
# another source to local policy), across a kill and restart too (issue #61).
check_ownership() {
    local ours4 ours6 taken4 taken6 other=198.18.77.0/24
    ours4=$(prefix ebgp v4 static)
    ours6=$(prefix ebgp v6 static)
    taken4=$(prefix ebgp v4 conn)
    taken6=$(prefix ebgp v6 conn)
    expect_holders 4 "$ours4" "bgp 10.1.0.2" before 5

    kill -9 "$DAEMON"
    wait "$DAEMON" 2>/dev/null || true
    # While it is away, static routes take two of its prefixes and another BGP
    # speaker adds a route of its own, all at the daemon's metric.
    ip -n "$DUT" route replace "$taken4" via 10.2.0.2 metric 20 proto static
    ip -n "$DUT" -6 route replace "$taken6" via fd00:2::2 metric 20 proto static
    ip -n "$DUT" route add "$other" via 10.2.0.2 metric 20 proto bgp
    start_daemon
    wait_established || return
    sleep 5

    grep -q 'removed the routes a previous run left behind' "$WORK/pathvectord.log" ||
        fail "restart: nothing recorded was removed"
    expect_holders 4 "$other" "bgp 10.2.0.2" "another speaker's route" 2
    expect_holders 4 "$taken4" "static 10.2.0.2" "static route" 2
    expect_holders 6 "$taken6" "static fd00:2::2" "static route" 2
    expect_holders 4 "$ours4" "bgp 10.1.0.2" reinstalled 5
    expect_holders 6 "$ours6" "bgp fd00:1::2" reinstalled 5
    grep -q -- "^$taken4 " <<<"$(birdctl "$OBS_E" show route)" ||
        fail "$taken4 is not advertised while another route holds it"

    # The other routes go away: the daemon installs on its own.
    ip -n "$DUT" route del "$taken4" proto static
    ip -n "$DUT" -6 route del "$taken6" proto static
    expect_holders 4 "$taken4" "bgp 10.1.0.2" "after the static went" 40
    expect_holders 6 "$taken6" "bgp fd00:1::2" "after the static went" 40
}

# The status line of /readyz, and its body.
readyz() {
    dut bash -c 'exec 3<>/dev/tcp/127.0.0.1/9100 &&
        printf "GET /readyz HTTP/1.1\r\n\r\n" >&3 && cat <&3' 2>/dev/null || true
}

expect_ready() { # "200" or "503" step
    local got tries
    for ((tries = 0; tries < 160; tries++)); do
        got=$(readyz)
        [[ $got == "HTTP/1.1 $1 "* ]] && return 0
        sleep 0.25
    done
    fail "$2: /readyz is not $1: ${got:-no answer}"
}

# A journal that stops being writable while the daemon runs: no kernel route is
# changed, readiness fails and says why, and once it can be written again what
# waited is applied. A read-only filesystem mounted over its directory, in the
# daemon's own mount namespace, takes the file away and refuses a new one.
check_journal() {
    local p4 p6
    p4=$(prefix ebgp v4 static)
    p6=$(prefix ebgp v6 static)
    expect_via 4 "$p4" "10.1.0.2 link1" "before the journal fails"
    expect_ready 200 "before the journal fails"

    nsenter -t "$DAEMON" -m mount -t tmpfs -o ro tmpfs "$WORK/journal"
    expect_ready 503 "journal unwritable"
    grep -q 'kernel_fib_journal_unwritable' <<<"$(readyz)" ||
        fail "journal unwritable: /readyz does not name it"
    # The routes' gateway moves: they would be rewritten.
    ip -n "$DUT" route replace 192.0.2.0/24 via 10.2.0.2
    ip -n "$DUT" -6 route replace fd00:c2::/64 via fd00:2::2
    sleep 3
    expect_via 4 "$p4" "10.1.0.2 link1" "kernel unchanged while unrecordable"
    expect_via 6 "$p6" "fd00:1::2 link1" "kernel unchanged while unrecordable"
    grep -q 'No kernel route is changed until the journal can be written' \
        "$WORK/pathvectord.log" || fail "journal unwritable: not reported in the log"

    nsenter -t "$DAEMON" -m umount "$WORK/journal"
    expect_ready 200 "journal writable again"
    expect_via 4 "$p4" "10.2.0.2 link2" "applied after recovery"
    expect_via 6 "$p6" "fd00:2::2 link2" "applied after recovery"
    ip -n "$DUT" route replace 192.0.2.0/24 via 10.1.0.2
    ip -n "$DUT" -6 route replace fd00:c2::/64 via fd00:1::2
    expect_via 4 "$p4" "10.1.0.2 link1" restored
}

# A journal that cannot be used at startup: the daemon says so and does not
# start.
check_unwritable_journal() {
    local status=0
    # The running daemon holds the ports a second one would need first.
    kill "$DAEMON"
    wait "$DAEMON" 2>/dev/null || true
    sed 's|^fib_journal = .*|fib_journal = "/proc/no-journal-here"|' \
        "$WORK/pathvectord.toml" >"$WORK/unwritable.toml"
    ip netns exec "$DUT" timeout 20 "$PATHVECTORD" "$WORK/unwritable.toml" \
        >"$WORK/unwritable.log" 2>&1 || status=$?
    [[ $status == 1 ]] || fail "unwritable journal: exit status $status, expected 1"
    grep -q 'cannot use the kernel route journal /proc/no-journal-here' \
        "$WORK/unwritable.log" || fail "unwritable journal: not explained"
}

# With any one query failing, an observation must fail rather than report the
# route absent. Each case runs with that helper replaced.
negative_controls() { # observation...
    local fault
    for fault in \
        'cli() { return 42; }' \
        'birdctl() { return 42; }' \
        'birdctl() { echo "BIRD 2 ready."; }' \
        'dut() { return 42; }' \
        'dut() { [[ $* == *-4* ]] && return 42; ip netns exec "$DUT" "$@"; }' \
        'dut() { [[ $* == *-6* ]] && return 42; ip netns exec "$DUT" "$@"; }'; do
        if (
            eval "$fault"
            "$@"
        ) >/dev/null 2>&1; then
            fail "negative control: '$*' succeeded with $fault"
        fi
    done
}

# Changes made while the daemon runs. Prints "step<TAB>observation" rows.
dynamic_checks() { # scenario
    local scenario=$1 via4=10.1.0.2 p=100.64.7.0/24
    report() {
        local sel=no e=no best observed installed
        best=$(daemon_routes) || return 1
        observed=$(observer_routes "$OBS_E") || return 1
        installed=$(installed_tables $p) || return 1
        grep -qF -- "$p" <<<"$best" && sel=yes
        grep -q -- "^$p " <<<"$observed" && e=yes
        printf '%s\torig\tv4\tnone:%s\t%s\t%s\t-\t%s\n' "$scenario" "$1" $sel $e \
            "$installed"
    }
    # The next hop of originated prefix $p gains a route in main, then in the
    # daemon's table (when different), then loses both.
    ip -n "$DUT" route add 203.0.113.0/24 via $via4 || return 1
    sleep 2
    report add-main || return 1
    if [[ $scenario == empty ]]; then
        ip -n "$DUT" route add 203.0.113.0/24 via $via4 dev link1 onlink table 100 || return 1
        sleep 2
        report add-table100 || return 1
        ip -n "$DUT" route del 203.0.113.0/24 table 100 || return 1
    fi
    ip -n "$DUT" route del 203.0.113.0/24 table main || return 1
    sleep 2
    # The removal row expects absence, so this is where a query that fails
    # silently would pass.
    negative_controls report removed
    report removed
}

# A table of its own without next_hop_table: the daemon says what to add and
# does not start (issue #300).
check_refused() {
    local status=0
    dut_config 100
    ip netns exec "$DUT" timeout 20 "$PATHVECTORD" "$WORK/pathvectord.toml" \
        >"$WORK/pathvectord.log" 2>&1 || status=$?
    [[ $status == 1 ]] || fail "refused: exit status $status, expected 1"
    grep -q 'next_hop_table = 254' "$WORK/pathvectord.log" ||
        fail "refused: the message does not name the setting to add"
}

run_scenario() { # name
    local scenario=$1 table next_hop_table="" ns class family
    case $scenario in
    default | defaultroute) table=254 ;;
    split) table=100 next_hop_table=254 ;;
    empty | covering) table=100 next_hop_table=100 ;;
    all) table=0 ;;
    refused) table=100 ;;
    *)
        fail "unknown scenario $scenario"
        return
        ;;
    esac
    echo "== scenario $scenario (fib_table = $table, next_hop_table = ${next_hop_table:-unset})" >&2
    cleanup
    rm -rf "${WORK:?}"/*
    setup_topology
    setup_dut_routes "$scenario"
    if [[ $scenario == refused ]]; then
        check_refused
        mkdir -p "$OUT/$scenario"
        cp "$WORK"/pathvectord.log "$WORK"/pathvectord.toml "$OUT/$scenario/"
        return
    fi
    source_config "$SRC_E" ebgp 65002 1
    source_config "$SRC_I" ibgp 65001 2
    observer_config "$OBS_E" 65003 3
    observer_config "$OBS_I" 65001 4
    dut_config $table "$next_hop_table"
    for ns in "$SRC_E" "$SRC_I" "$OBS_E" "$OBS_I"; do
        ip netns exec "$ns" bird -c "$WORK/$ns.conf" -s "$WORK/$ns.ctl"
    done
    start_daemon
    wait_established || return

    for family in v4 v6; do
        for class in $(classes orig $family); do
            cli route originate "$(prefix orig $family "$class")" \
                --next-hop "$(next_hop orig $family "$class")" >/dev/null
        done
    done
    sleep 5

    check_received "$scenario"
    # 2: a harness check failed, as opposed to 1: the results differ.
    observe "$scenario" >>"$RESULTS" || exit 2
    snapshot_evidence "$OUT/$scenario"
    if [[ $scenario == default || $scenario == split ]]; then
        check_gateways
    fi
    if [[ $scenario == default || $scenario == split || $scenario == empty ]]; then
        dynamic_checks "$scenario" >>"$RESULTS" || exit 2
    fi
    if [[ $scenario == default ]]; then
        check_ownership
        check_journal
        # Last: it stops the daemon.
        check_unwritable_journal
    fi
    cp "$WORK"/*.log "$WORK"/*.toml "$WORK"/*.conf "$OUT/$scenario/"
}

# ── Checks ───────────────────────────────────────────────────────────────────

# These come from the RFC, so they are not taken from the baseline.
check_invariants() {
    local scenario source family class sel e i installed
    # No rows would satisfy every check below.
    for scenario in $SCENARIOS; do
        # `refused` checks that the daemon does not start, and records nothing.
        [[ $scenario == refused ]] && continue
        grep -q "^$scenario"$'\t' "$RESULTS" || fail "scenario $scenario produced no rows"
    done
    while IFS=$'\t' read -r scenario source family class sel e i installed; do
        local row="$scenario $source $family $class" dropped=""
        # IPv6 OriginateRoute drops the next hop, so nothing is validated.
        [[ $source == orig && $family == v6 ]] && dropped=yes
        # RFC 4271 §9.1.2: "If the NEXT_HOP attribute of a BGP route depicts an
        # address that is not resolvable [...] the BGP route MUST be excluded
        # from the Phase 2 decision function."
        # A default route does match, so there `none` is resolvable.
        if [[ $scenario != defaultroute && $class == none ]] &&
            [[ $sel == yes || $e == yes || $i == yes ]]; then
            if [[ -n $dropped ]]; then
                echo "KNOWN DEFECT: $row is advertised (OriginateRoute drops an IPv6 next hop)"
            else
                fail "$row has an unresolvable next hop but is selected or advertised"
            fi
        fi
        # A blackholed next hop is never resolvable where its table is used.
        if [[ -z $dropped && $scenario =~ ^(default|split|all|defaultroute)$ && $class == bh ]] &&
            [[ $sel == yes || $e == yes || $i == yes ]]; then
            fail "$row has a blackholed next hop but is selected or advertised"
        fi
        # Only a BGP route covers `bgp` where there is no default route.
        if [[ -z $dropped && $scenario != defaultroute && $scenario != covering && $class == bgp ]] &&
            [[ $sel == yes || $e == yes || $i == yes ]]; then
            fail "$row is covered by a BGP route alone but is selected or advertised"
        fi
        # RFC 4271 §3.2: "the Routing Table is used for resolution of the
        # next-hop addresses". Where that table is main, these are in it.
        if [[ $scenario =~ ^(default|split|defaultroute)$ &&
            $class =~ ^(conn|static|ospf|mainonly)$ ]] &&
            [[ $sel != yes || $e != yes ]]; then
            fail "$row is resolvable in the main table but not advertised"
        fi
        # RFC 4271 §5.1.3: a selected route is installed with the immediate
        # next hop, so one received from a peer is in a table. (Originated
        # IPv4 routes are not installed when originated; not covered here.)
        if [[ $source != orig && $sel == yes && $installed == - ]]; then
            fail "$row is selected but not installed"
        fi
        # RFC 4271 §9.1.2: a route covering its own NEXT_HOP more specifically
        # than what resolves it "would become unresolvable if installed". Only
        # a write into the resolving table can do that: in `split` it goes
        # into another, so there the route is feasible.
        if [[ $class == self && $scenario != split && $sel != no ]]; then
            fail "$row would resolve its own next hop but is selected"
        fi
        if [[ $class == self && $scenario == split ]] &&
            [[ $sel != yes || $e != yes || $installed != 100 ]]; then
            fail "$row cannot affect resolution but is held back"
        fi
    done <"$RESULTS"
}

# The failing workload of issue #186: reachable through main, held back when
# resolution is left to an empty table. `split` is the same install table with
# next_hop_table = 254.
report_gap() {
    awk -F'\t' '$1 == "empty" && !($2 == "orig" && $3 == "v6") &&
            $4 ~ /^(conn|static|ospf|mainonly)$/ {
            total++; if ($5 == "no") held++ }
        END { printf "next_hop_table naming an empty table: %d of %d routes with a next hop reachable via main are not selected\n",
            held, total }' "$RESULTS"
}


: >"$RESULTS"
for s in $SCENARIOS; do
    run_scenario "$s"
done

echo
column -t "$RESULTS"
echo
check_invariants
report_gap
echo "results and evidence: $OUT"

if ((FAILED)); then
    exit 2
fi
if [[ $SCENARIOS == "$ALL_SCENARIOS" ]]; then
    if diff -u <(grep -v '^#' "$HERE/baseline.tsv") "$RESULTS"; then
        echo "results equal baseline.tsv"
    else
        echo "results DIFFER from baseline.tsv (see README.md)" >&2
        exit 1
    fi
fi
