#!/usr/bin/env bash
# Shows ironbgp blocking and unblocking one address on a real router (FRR), in
# containers on this machine. Checks every claim it prints and exits non-zero
# if one is false. `just demo` and `just demo-down` run this.
#
#   demo.sh                 use the published image
#   demo.sh --build         build ironbgpd and its client from this checkout
#   demo.sh --image NAME    use a local image
#   demo.sh down            remove what the demo created
#
# The lab is lab/frr-block under its default name, so the commands in the
# handbook's labs work on it. Its IRONBGP_LAB_* variables work here too, e.g.
# IRONBGP_LAB_ROUTER_CONF=router/controls/deny-import.conf to see a failure.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

published=ghcr.io/dbrucknr/ironbgp:main
topology=lab/frr-block/topology.clab.yml
export IRONBGP_LAB_NAME=ironbgp-frr-block
speaker=clab-$IRONBGP_LAB_NAME-speaker
router=clab-$IRONBGP_LAB_NAME-router
source=clab-$IRONBGP_LAB_NAME-source
target=203.0.113.10
neighbour=203.0.113.11

# containerlab labels each container with its directory under this one, which
# is how the demo tells its own lab from one deployed by hand.
state=${XDG_CACHE_HOME:-$HOME/.cache}/ironbgp-demo
export CLAB_LABDIR_BASE=$state
log=$state/containerlab.log
remove="just demo-down"
command -v just >/dev/null || remove="./scripts/demo.sh down"

say() { printf '%s\n' "$*"; }
step() { printf '\n== %s\n' "$*"; }
fail() {
    printf '\nFAILED: %s\n' "$*" >&2
    exit 1
}

# Prints a command, runs it, and shows its output. Keeps the output in $out and
# the exit status in $status. Shows stderr only if the command failed.
run() {
    say "  \$ $1"
    status=0
    out=$(bash -c "$1" 2>"$state/stderr") || {
        status=$?
        out+=$(cat "$state/stderr")
    }
    sed '/^$/d; s/^/    /' <<<"$out"
}

# wait_for SECONDS COMMAND...: retries until the command succeeds.
wait_for() {
    local deadline=$((SECONDS + $1))
    shift
    until "$@"; do
        ((SECONDS < deadline)) || return 1
        sleep 0.2
    done
}

containers() { docker ps -a --filter "label=containerlab=$IRONBGP_LAB_NAME" "$@"; }
foreign() { [ -n "$(containers --format '{{.Label "clab-node-lab-dir"}}' | grep -vF "$state/")" ]; }
refuse_foreign() {
    ! foreign || fail "a lab named $IRONBGP_LAB_NAME is here that the demo did not start, so it was left alone.
To remove it: containerlab destroy --name $IRONBGP_LAB_NAME --cleanup"
}

neighbor() { docker exec "$router" vtysh -c "show bgp neighbors 198.51.100.2 json" 2>/dev/null; }
session_up() { [[ $(neighbor) == *'"bgpState":"Established"'* ]]; }
session_count() { neighbor | grep -o '"connectionsEstablished":[0-9]*'; }
bgp_route() { docker exec "$router" vtysh -c "show bgp ipv4 unicast $target/32" 2>&1; }
kernel_route() { docker exec "$router" ip route show exact "$target/32"; }
has_route() { [[ $(bgp_route) == *"from 198.51.100.2"* ]]; }
no_route() { [[ $(bgp_route) == *"Network not in table"* ]]; }
drops() { [[ $(kernel_route) == blackhole* ]]; }
no_drop() {
    local route
    route=$(kernel_route) && [ -z "$route" ]
}

# ping_gets COUNT ADDRESS: 3 pings, of which COUNT must be answered. A ping
# that could not run prints no count, so it never passes for a blocked one.
ping_gets() {
    run "docker exec $source ping -q -c 3 -i 0.2 -W 1 $2"
    grep -q "3 packets transmitted, $1 received" <<<"$out"
}

prerequisites() {
    local missing=""
    [ "$(uname -s)" = Linux ] || missing+="
- Linux. On macOS or Windows, use a Linux virtual machine."
    if ! command -v docker >/dev/null; then
        missing+="
- Docker, which runs the containers: https://docs.docker.com/engine/install/"
    elif ! docker info >/dev/null 2>&1; then
        missing+="
- Access to Docker. Start it (sudo systemctl start docker), and let your user
  use it (sudo usermod -aG docker \$USER, then log out and in)."
    fi
    if ! command -v containerlab >/dev/null; then
        missing+="
- containerlab, which wires containers into a network: https://containerlab.dev/install/"
    elif [ "$(id -u)" != 0 ] && [[ " $(id -nG) " != *" clab_admins "* ]]; then
        missing+="
- Permission to run containerlab: sudo usermod -aG clab_admins \$USER, then log
  out and in."
    fi
    [ -z "$missing" ] || fail "the demo needs:$missing"
}

# Two demos at once would deploy over each other.
lock() {
    mkdir -p "$state"
    exec 9>"$state/lock"
    flock -n 9 || fail "another 'just demo' or 'just demo-down' is at work. Try again when it ends."
}

interrupted() {
    printf '\nInterrupted.\n' >&2
    exit 130
}

# Runs containerlab in a session of its own, so that Ctrl-C takes effect only
# when it is done, seconds later. Interrupted, it leaves network links or
# /etc/hosts entries that `containerlab destroy` does not remove.
clab() { setsid -w containerlab "$@" -t "$topology" >"$log" 2>&1; }

destroy() {
    trap '' INT TERM
    local left failed=""
    clab destroy --cleanup || failed=1
    [ -z "$failed" ] || cat "$log" >&2
    left=$(containers --format '{{.Names}}')
    [ -z "$left" ] || fail "these containers could not be removed:
$left
To remove them by force: docker rm -f" $left
    [ -z "$failed" ] || fail "the containers are gone, but containerlab reported the error above, so something else
may be left: the Docker network clab, or entries in /etc/hosts. Its log: $log"
    rm -rf "${state:?}"/{deployed,"clab-$IRONBGP_LAB_NAME"}
    trap interrupted INT TERM
}

down() {
    refuse_foreign
    if [ ! -d "$state" ] && [ -z "$(containers -q)" ]; then
        say "Nothing to remove: the demo is not running."
        return
    fi
    lock
    destroy
    rm -rf "$state"
    say "Removed the demo's containers, network and files."
    say "Docker keeps the images it downloaded, so the next demo starts faster."
}

get_image() {
    case $1 in
    build)
        image=ironbgp-demo:checkout
        say "Building ironbgp from this checkout. The first build takes several minutes."
        docker build --target ironbgpd -f tools/ironbgp-e2e/Dockerfile.ironbgpd -t "$image" \
            --label "org.opencontainers.image.revision=$(git describe --always --dirty --exclude '*')" .
        ;;
    "$published")
        image=$1
        say "Getting the published image, $image (40 MB the first time)."
        if ! docker pull -q "$image" >/dev/null; then
            docker image inspect "$image" >/dev/null 2>&1 ||
                fail "could not download $image. To build it here instead: just demo --build"
            say "Could not check for a newer one; using the copy on this machine."
        fi
        ;;
    *) image=$1 ;;
    esac
    local error
    error=$(docker run --rm --network none --entrypoint ironbgp "$image" --version 2>&1 >/dev/null) ||
        fail "the image $image has no working ironbgp client.
To build one from this checkout: just demo --build
Docker said: ${error%%$'\n'*}"
}

deploy() {
    step "Starting a small network in containers"
    say "source ---- router ---- sink     source sends traffic to sink, through the router"
    say "              |"
    say "           speaker               runs ironbgp, which tells the router what to block"
    export IRONBGP_LAB_SPEAKER_IMAGE=$image
    # containerlab would download them too, but must not be interrupted. The
    # topology writes its image names as shell does: ${VARIABLE:=default}.
    local name names
    names=$(sed -n 's/^ *image: //p' "$topology" | sort -u | tr '\n' ' ')
    for name in $(eval "echo $names"); do
        docker image inspect "$name" >/dev/null 2>&1 && continue
        say "  downloading ${name%@*}"
        docker pull -q "$name" >/dev/null || fail "could not download $name"
    done
    clab deploy || fail "containerlab could not start the network:
$(tail -n 15 "$log")"
    touch "$state/deployed"
    say "  started: $(containers --format '{{.Label "clab-node-name"}}' | sort | paste -sd ' ')"
}

wait_for_session() {
    step "Waiting for ironbgp and the router to connect"
    say "They talk BGP, the protocol routers use to tell each other where to send traffic."
    local start=$SECONDS
    printf '  '
    until session_up; do
        ((SECONDS - start < 60)) || {
            say
            run "docker exec $router vtysh -c \"show bgp summary\""
            fail "they did not connect within 60 seconds. ironbgp's log: docker logs $speaker"
        }
        printf '.'
        sleep 1
    done
    say " connected after $((SECONDS - start)) seconds"
    local commit
    commit=$(docker inspect -f '{{index .Config.Labels "org.opencontainers.image.revision"}}' "$speaker")
    [[ $commit =~ ^[0-9a-f]{40}$ ]] && commit=${commit:0:8}
    say "  running $(docker exec "$speaker" ironbgp --version), commit ${commit:-unknown}, image $(docker inspect -f '{{.Config.Image}}' "$speaker")"
}

story() {
    local before
    before=$(session_count) || fail "the router does not report its connection to ironbgp"

    step "1. Before: source can reach $target"
    ping_gets 3 $target || fail "source should reach $target before anything is blocked."

    step "2. ironbgp announces a block for $target"
    say "The label 64496:666 is what this router is set up to read as \"drop this traffic\"."
    run "docker exec $speaker ironbgp route originate $target/32 --next-hop 198.51.100.2 --community 64496:666"
    [ "$status" = 0 ] || fail "ironbgp did not accept the request."

    step "3. The router has the route, and drops the traffic"
    wait_for 10 has_route || {
        run "docker exec $router vtysh -c \"show bgp ipv4 unicast $target/32\""
        fail "the route did not reach the router's table. Either ironbgp did not send it or the router refused it."
    }
    say "What the router learned from ironbgp (198.51.100.2):"
    run "docker exec $router vtysh -c \"show bgp ipv4 unicast $target/32\""
    wait_for 10 drops || fail "the router has the route but does not drop traffic for it."
    say "What it does with packets for that address (\"blackhole\" means drop):"
    run "docker exec $router ip route show exact $target/32"
    say "So source gets no answer:"
    ping_gets 0 $target || fail "traffic to $target should have stopped."
    say "Only that address is blocked. The one next to it still answers:"
    ping_gets 3 $neighbour || fail "$neighbour is not blocked, so it should still answer."

    step "4. ironbgp withdraws the block, and traffic flows again"
    run "docker exec $speaker ironbgp route withdraw $target/32"
    [ "$status" = 0 ] || fail "ironbgp did not accept the request."
    { wait_for 10 no_route && wait_for 10 no_drop; } || fail "the router still has the route after the withdrawal."
    say "The router no longer has the route, and source gets answers again:"
    run "docker exec $router vtysh -c \"show bgp ipv4 unicast $target/32\""
    ping_gets 3 $target || fail "source should reach $target again."
    # Losing the connection would also have removed the route.
    { session_up && [ "$(session_count)" = "$before" ]; } ||
        fail "the connection between ironbgp and the router dropped during the demo."
}

next_steps() {
    cat <<END

== It worked. The network is still running, for you to try:

List the routes ironbgp announces (none now):
  docker exec $speaker ironbgp route list-originated
Block the other address:
  docker exec $speaker ironbgp route originate $neighbour/32 --next-hop 198.51.100.2 --community 64496:666
Ask the router what it has learned:
  docker exec $router vtysh -c "show bgp ipv4 unicast"
Check the traffic:
  docker exec $source ping -c 3 -W 1 $neighbour
Unblock it:
  docker exec $speaker ironbgp route withdraw $neighbour/32
Watch it live (q quits):
  docker exec -it $speaker ironbgp dashboard

Remove everything the demo started:
  $remove
END
}

# On any failure, says what is left and how to remove it.
leftovers() {
    [ "$?" != 0 ] || return 0
    local names
    names=$(containers --format '{{.Names}} ({{.State}})' 2>/dev/null) || true
    if [ -n "$names" ]; then
        printf '\nStill here, so that you can look around:\n%s\nTo remove it: %s\n' "$names" "$remove" >&2
    elif [ -e "$log" ]; then
        printf '\nNo containers are left. containerlab'"'"'s log: %s\nTo remove what else may remain: %s\n' "$log" "$remove" >&2
    else
        rm -rf "$state"
        printf '\nNothing is left to remove.\n' >&2
    fi
}

main() {
    local want=$published chosen=""
    case ${1-} in
    "") ;;
    down) ;;
    --build) want=build chosen=1 ;;
    --image) want=${2:?--image needs the name of an image} chosen=1 ;;
    *) fail "unknown option $1. Use: just demo [--build | --image NAME]" ;;
    esac
    prerequisites
    if [ "${1-}" = down ]; then
        down
        return
    fi
    refuse_foreign
    lock
    trap leftovers EXIT
    trap interrupted INT TERM

    if [ -e "$state/deployed" ] && [ -n "$(containers -q)" ] && [ -z "$(containers -q --filter status=exited)" ]; then
        [ -z "$chosen" ] || fail "the demo is already running, so ${1} would have no effect. First run: $remove"
        say "The demo is already running, so this uses the same network. To start afresh: $remove"
        for address in $target $neighbour; do
            docker exec "$speaker" ironbgp route withdraw "$address/32" >/dev/null 2>&1 || true
        done
        wait_for_session
        wait_for 10 no_route || fail "the router still blocks $target from an earlier run."
    else
        if [ -n "$(containers -q)" ]; then
            say "An earlier demo stopped half way. Removing it and starting again."
            destroy
        fi
        get_image "$want"
        deploy
        wait_for_session
    fi
    story
    next_steps
}

main "$@"
