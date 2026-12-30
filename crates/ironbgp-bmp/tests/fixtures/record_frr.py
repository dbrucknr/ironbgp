#!/usr/bin/env python3
"""Records frr-10.7.1.bmp and frr-10.7.1.json. Runs inside FRR's own image; from
the repository root:

    docker run --rm --hostname frr --network none \\
        --cap-add NET_ADMIN --cap-add SYS_ADMIN \\
        -v "$PWD/crates/ironbgp-bmp/tests/fixtures:/fixtures" \\
        --entrypoint python3 \\
        quay.io/frrouting/frr@sha256:e995beaa50fdc9edb35eadcfefa29b7f062cc06f2b812613789b68fa541554d2 \\
        /fixtures/record_frr.py

It takes about a minute and prints each step. The container has no network: the
router (AS 64496) and its two neighbors are bgpd processes in network
namespaces of their own on a bridge, so no address here can meet one of the
host's. Neighbor A (AS 64497, 192.0.2.2) carries IPv4 and IPv6 unicast over
IPv4; neighbor B (AS 65550, 2001:db8::3) IPv6 unicast over IPv6.

After each step the script waits until FRR's tables hold what the step should
leave and the BMP stream has been silent for QUIET seconds, then saves how many
bytes had arrived and FRR's own tables, from `vtysh ... json`. The tables are
never derived from the BMP bytes: they are the expected values of
tests/interop_frr.rs.
"""

import json
import os
import socket
import subprocess
import sys
import threading
import time

OUT = "/fixtures/frr-10.7.1"
A, B = "192.0.2.2", "2001:db8::3"
BMP_PORT = 11019
QUIET = 3
TIMEOUT = 60

# A's import policy rejects one prefix of each family, so pre- and post-policy
# differ in routes, and changes the communities of the rest, so they differ in
# attributes. LOCAL_PREF 200 makes A's path the best for 2001:db8:5::/48, which
# B announces too. Long timers keep mirrored KEEPALIVEs out of the capture.
ROUTER = f"""
ip prefix-list REJECTED permit 198.51.100.128/25
ipv6 prefix-list REJECTED permit 2001:db8:dead::/48
route-map A-IN deny 1
 match ip address prefix-list REJECTED
route-map A-IN deny 2
 match ipv6 address prefix-list REJECTED
route-map A-IN permit 3
 set local-preference 200
 set community 64496:1 additive
route-map B-IN permit 1
route-map NONE deny 1
router bgp 64496
 bgp router-id 192.0.2.1
 no bgp default ipv4-unicast
 no bgp network import-check
 timers bgp 600 1800
 neighbor {A} remote-as 64497
 neighbor {B} remote-as 65550
 address-family ipv4 unicast
  network 192.0.2.128/25
  neighbor {A} activate
  neighbor {A} soft-reconfiguration inbound
  neighbor {A} route-map A-IN in
  neighbor {A} route-map NONE out
 exit-address-family
 address-family ipv6 unicast
  network 2001:db8:c::/48
  neighbor {A} activate
  neighbor {A} soft-reconfiguration inbound
  neighbor {A} route-map A-IN in
  neighbor {A} route-map NONE out
  neighbor {B} activate
  neighbor {B} soft-reconfiguration inbound
  neighbor {B} route-map B-IN in
  neighbor {B} route-map NONE out
 exit-address-family
 bmp targets station
  bmp mirror
  bmp monitor ipv4 unicast pre-policy
  bmp monitor ipv4 unicast post-policy
  bmp monitor ipv4 unicast loc-rib
  bmp monitor ipv6 unicast pre-policy
  bmp monitor ipv6 unicast post-policy
  bmp monitor ipv6 unicast loc-rib
"""

NEIGHBOR_A = """
route-map ATTRIBUTES permit 1
 set community 64497:1
 set metric 10
route-map OUT permit 1
 set ipv6 next-hop global 2001:db8::2
router bgp 64497
 bgp router-id 192.0.2.2
 no bgp default ipv4-unicast
 no bgp network import-check
 timers bgp 600 1800
 neighbor 192.0.2.1 remote-as 64496
 address-family ipv4 unicast
  network 198.51.100.0/25 route-map ATTRIBUTES
  network 198.51.100.128/25
  network 203.0.113.0/24
  neighbor 192.0.2.1 activate
  neighbor 192.0.2.1 route-map OUT out
 exit-address-family
 address-family ipv6 unicast
  network 2001:db8:5::/48
  network 2001:db8:a::/48
  network 2001:db8:dead::/48
  neighbor 192.0.2.1 activate
  neighbor 192.0.2.1 route-map OUT out
 exit-address-family
"""

NEIGHBOR_B = """
route-map OUT permit 1
router bgp 65550
 bgp router-id 192.0.2.3
 no bgp default ipv4-unicast
 no bgp network import-check
 timers bgp 600 1800
 neighbor 2001:db8::1 remote-as 64496
 address-family ipv6 unicast
  network 2001:db8:5::/48
  network 2001:db8:b::/48
  neighbor 2001:db8::1 activate
  neighbor 2001:db8::1 route-map OUT out
 exit-address-family
"""


# ── Network and daemons ──────────────────────────────────────────────────────


def run(*argv):
    subprocess.run(argv, check=True)


def configure_link(ns, dev, addresses):
    # Fixed link-local addresses, not ones made from a random MAC.
    run(*ns, "ip", "link", "set", dev, "addrgenmode", "none")
    for a in addresses:
        run(*ns, "ip", "addr", "add", a, "dev", dev, *(["nodad"] if ":" in a else []))
    run(*ns, "ip", "link", "set", dev, "up")


def namespace(port, addresses):
    """A network namespace on the bridge; returns the command prefix to enter it."""
    holder = subprocess.Popen(["unshare", "-n", "sleep", "infinity"])
    own = os.readlink("/proc/self/ns/net")
    while os.readlink(f"/proc/{holder.pid}/ns/net") == own:
        time.sleep(0.05)
    peer = ("peer", "name", "eth0", "netns", str(holder.pid))
    run("ip", "link", "add", port, "type", "veth", *peer)
    run("ip", "link", "set", port, "master", "br0", "addrgenmode", "none", "up")
    ns = ["nsenter", "-t", str(holder.pid), "-n"]
    configure_link(ns, "eth0", addresses)
    return ns


def start(ns, name, space, config="", *args):
    """Starts an FRR daemon; `space` is its FRR pathspace ("" is the default)."""
    etc, state = f"/etc/frr/{space}", f"/var/run/frr/{space}"
    os.makedirs(etc, exist_ok=True)
    os.makedirs(state, exist_ok=True)
    for path, text in ((f"{etc}/vtysh.conf", ""), (f"{etc}/{name}.conf", config)):
        with open(path, "w") as f:
            f.write(text)
    run("chown", "-R", "frr:frr", etc, state)
    pathspace = ["-N", space] if space else []
    run(*ns, f"/usr/lib/frr/{name}", "-d", "-f", f"{etc}/{name}.conf", *pathspace, *args)


def vtysh(*commands, space=""):
    argv = ["vtysh"] + (["-N", space] if space else [])
    for c in commands:
        argv += ["-c", c]
    r = subprocess.run(argv, capture_output=True, text=True)
    if r.returncode:
        sys.exit(f"{commands}: {r.stdout}{r.stderr}")
    return r.stdout


def configure(asn, *commands, space=""):
    out = vtysh("configure terminal", f"router bgp {asn}", *commands, space=space)
    if out.strip():
        sys.exit(f"{commands}: {out}")


# ── The BMP stream, kept as bytes ────────────────────────────────────────────

stream = bytearray()
last_byte = time.monotonic()


def receive(listener):
    global last_byte
    connection, _ = listener.accept()
    while data := connection.recv(65536):
        stream.extend(data)
        last_byte = time.monotonic()


def message_types():
    """The type of each whole message, and where the last one ends."""
    at, types = 0, []
    while at + 6 <= len(stream):
        length = int.from_bytes(stream[at + 1 : at + 5], "big")
        if at + length > len(stream):
            break
        types.append(stream[at + 5])
        at += length
    return types, at


# ── FRR's own tables ─────────────────────────────────────────────────────────


def route(path):
    """A path of `show bgp <family> unicast detail json`."""
    return {
        "as_path": path["aspath"]["string"].replace("Local", ""),
        "origin": path["origin"],
        "med": path.get("metric"),
        "local_pref": path.get("locPrf"),
        "next_hops": [h["ip"] for h in path["nexthops"]],
        "communities": path.get("community", {}).get("list", []),
    }


def tables():
    """{table: {prefix: route}}, a table being "loc-rib" or "<pre|post> <peer>"."""
    result = {"loc-rib": {}}
    for peer in (A, B):
        result[f"pre {peer}"], result[f"post {peer}"] = {}, {}
    for family in ("ipv4", "ipv6"):
        # The table of routes that passed import policy, with every path:
        # each neighbor's are its post-policy Adj-RIB-In, the best the Loc-RIB.
        shown = json.loads(vtysh(f"show bgp {family} unicast detail json"))
        for prefix, entry in shown["routes"].items():
            for path in entry["paths"] if isinstance(entry, dict) else entry:
                if path.get("bestpath", {}).get("overall"):
                    result["loc-rib"][prefix] = route(path)
                if path["peer"]["peerId"] in (A, B) and path.get("valid"):
                    result[f"post {path['peer']['peerId']}"][prefix] = route(path)
        # Not `received-routes detail json`: that shows the paths after import
        # policy. This form shows no communities.
        for peer in (A,) if family == "ipv4" else (A, B):
            command = f"show bgp {family} unicast neighbors {peer} received-routes json"
            for prefix, r in json.loads(vtysh(command))["receivedRoutes"].items():
                result[f"pre {peer}"][prefix] = {
                    "as_path": r["path"],
                    "origin": r["origin"],
                    "med": r["metric"],
                    "next_hops": [r.get("nextHop") or r["nextHopGlobal"]],
                }
    return result


def until(what, condition):
    deadline = time.monotonic() + TIMEOUT
    while not condition():
        if time.monotonic() > deadline:
            sys.exit(f"timed out waiting: {what}")
        time.sleep(0.2)


steps = []


def step(name, action, settled):
    """Does `action`, waits for `settled(tables)` and silence, saves both sides."""
    print(name, flush=True)
    before = len(stream)
    action()
    until(f"{name}: FRR's tables", lambda: settled(tables()))
    until(f"{name}: BMP messages", lambda: len(stream) > before)
    until(f"{name}: silence", lambda: time.monotonic() - last_byte > QUIET)
    shown, size = tables(), len(stream)
    if message_types()[1] != size:
        sys.exit(f"{name}: the stream stopped inside a message")
    if not settled(shown):
        sys.exit(f"{name}: FRR's tables changed again")
    filtered = {}
    for peer in (A, B):
        neighbor = json.loads(vtysh(f"show bgp neighbors {peer} json"))[peer]
        filtered[peer] = neighbor["prefixStats"]["inboundFiltered"]
    if len(stream) != size:
        sys.exit(f"{name}: BMP messages while FRR's tables were read")
    steps.append({"step": name, "bytes": size, "rejected": filtered, "tables": shown})


# ── The session ──────────────────────────────────────────────────────────────


def sizes(loc_rib, pre_a, post_a, pre_b, post_b):
    names = ("loc-rib", f"pre {A}", f"post {A}", f"pre {B}", f"post {B}")
    expected = dict(zip(names, (loc_rib, pre_a, post_a, pre_b, post_b)))
    return lambda shown: {n: len(shown[n]) for n in names} == expected


def one_statistics_report_each():
    configure(64496, "bmp targets station", "bmp stats interval 1000")
    # One each for the Loc-RIB, A and B.
    until("Statistics Reports", lambda: message_types()[0].count(1) >= 3)
    configure(64496, "bmp targets station", "no bmp stats")


def main():
    run("ip", "link", "set", "lo", "up")
    run("ip", "link", "add", "br0", "type", "bridge")
    configure_link([], "br0", ["192.0.2.1/24", "2001:db8::1/64", "fe80::1/64"])
    ns_a = namespace("va", ["192.0.2.2/24", "2001:db8::2/64", "fe80::2/64"])
    ns_b = namespace("vb", ["2001:db8::3/64", "fe80::3/64"])
    for ns, space, config, args in (
        ([], "", ROUTER, ["-M", "bmp"]),
        (ns_a, "a", NEIGHBOR_A, []),
        (ns_b, "b", NEIGHBOR_B, []),
    ):
        start(ns, "zebra", space)
        start(ns, "bgpd", space, config, *args)

    listener = socket.create_server(("127.0.0.1", BMP_PORT))
    threading.Thread(target=receive, args=(listener,), daemon=True).start()

    full = sizes(7, 6, 4, 2, 2)
    until("the BGP sessions", lambda: full(tables()))
    # 5 s after it starts (`bgp route-map delay-timer`) bgpd applies the
    # route-maps again and asks for a route refresh. Let that pass, so that the
    # first step holds the initial dump and nothing else.
    time.sleep(8)
    step(
        "initial dump",
        lambda: configure(
            64496,
            "bmp targets station",
            f"bmp connect 127.0.0.1 port {BMP_PORT} min-retry 100 max-retry 200",
        ),
        full,
    )
    step(
        "announce",
        lambda: configure(
            64497,
            "address-family ipv4 unicast",
            "network 203.0.113.64/26",
            "exit",
            "address-family ipv6 unicast",
            "network 2001:db8:a1::/48",
            space="a",
        ),
        sizes(9, 8, 6, 2, 2),
    )
    # 198.51.100.128/25 was only ever in the pre-policy Adj-RIB-In, and for
    # 2001:db8:5::/48 B's path takes over in the Loc-RIB.
    step(
        "withdraw",
        lambda: configure(
            64497,
            "address-family ipv4 unicast",
            "no network 198.51.100.0/25",
            "no network 198.51.100.128/25",
            "exit",
            "address-family ipv6 unicast",
            "no network 2001:db8:a::/48",
            "no network 2001:db8:5::/48",
            space="a",
        ),
        sizes(7, 4, 3, 2, 2),
    )
    step("statistics", one_statistics_report_each, sizes(7, 4, 3, 2, 2))
    step(
        "B closes the session",
        lambda: configure(65550, "neighbor 2001:db8::1 shutdown", space="b"),
        sizes(5, 4, 3, 0, 0),
    )
    step(
        "B returns",
        lambda: configure(65550, "no neighbor 2001:db8::1 shutdown", space="b"),
        sizes(7, 4, 3, 2, 2),
    )
    step(
        "the router closes A's session",
        lambda: configure(64496, f"neighbor {A} shutdown"),
        sizes(4, 0, 0, 2, 2),
    )

    with open(f"{OUT}.bmp", "wb") as f:
        f.write(stream)
    with open(f"{OUT}.json", "w") as f:
        f.write(one_route_a_line(steps))
    owner = os.stat("/fixtures")
    for suffix in ("bmp", "json"):
        os.chown(f"{OUT}.{suffix}", owner.st_uid, owner.st_gid)
    print(f"{len(stream)} bytes", flush=True)


def one_route_a_line(steps):
    """The steps as JSON, laid out so that a diff shows one route a line."""
    text = []
    for s in steps:
        shown = []
        for name, routes in s["tables"].items():
            lines = [f"    {json.dumps(p)}: {json.dumps(r)}" for p, r in routes.items()]
            shown.append(f"   {json.dumps(name)}: {{\n" + ",\n".join(lines) + "}")
        head = {k: v for k, v in s.items() if k != "tables"}
        text.append(json.dumps(head)[:-1] + ',\n  "tables": {\n' + ",\n".join(shown) + "}}")
    return "[" + ",\n ".join(text) + "]\n"


main()
