#!/usr/bin/env python3
"""Drives the observe lab from the host: bulk routes, and block/unblock bursts.

    burst.py load --count 3000          originate 3000 /32s from 198.18.0.0/15
    burst.py unload --count 3000        withdraw them again
    burst.py cycles --n 50 --hold 0.5 --gap 0.5 [--dst 203.0.113.10]

`cycles` blocks and unblocks one target with the `pathvector` client: before
each RPC it takes the host time, and after the RPC returns it marks that time
on the probe exporter (POST /mark, `pathvector-lab probe-exporter` on the
host), which judges the probe logs into block and unblock latencies. At the
end it waits until every mark it made is judged (each window is final
--settle seconds after it closes; README.md), then prints the cycles' own
p50/p99/max from GET /cycles, and the time the client itself took per RPC:
the measured latency includes the client's start (a process per RPC), which
`rpc` shows.

`load` and `unload` send one OriginateRoutes / WithdrawOriginatedRoutes RPC
with grpcurl (pinned image, gRPC reflection on the speaker). The routes carry
the lab block community 64496:666, so the router accepts and installs them:
its received/installed prefix counts move. 198.18.0.0/15 is the benchmarking
range (RFC 2544), so nothing here names a real network.

Environment: PATHVECTOR_ADDRESS (default http://clab-pv-observe-speaker:51200),
PV_OBS_CLI (default `pathvector`), PV_OBS_PROBE_URL (default
http://127.0.0.1:9102). Lab only.
"""

import argparse
import ipaddress
import json
import os
import statistics
import subprocess
import sys
import time
import urllib.error
import urllib.request

GRPCURL = ("fullstorydev/grpcurl@sha256:"
           "085e183ca334eb4e81ca81ee12cbb2b2737505d1d77f5e33dabc5d066593d998")
BLOCK_COMMUNITY = "64496:666"
BLOCK_COMMUNITY_U32 = 64496 << 16 | 666
NEXT_HOP = {4: "198.51.100.2", 6: "::"}

ADDRESS = os.environ.get("PATHVECTOR_ADDRESS", "http://clab-pv-observe-speaker:51200")
CLI = os.environ.get("PV_OBS_CLI", "pathvector")
PROBE = os.environ.get("PV_OBS_PROBE_URL", "http://127.0.0.1:9102")


def grpcurl(method, request):
    host = ADDRESS.split("://", 1)[-1]
    cmd = ["docker", "run", "--rm", "-i", "--network", os.environ.get("PV_OBS_MGMT_NET", "clab"),
           GRPCURL, "-plaintext", "-max-msg-sz", str(64 << 20), "-d", "@", host, method]
    r = subprocess.run(cmd, input=json.dumps(request), capture_output=True, text=True, timeout=300)
    if r.returncode != 0:
        sys.exit(f"grpcurl {method}: {r.stderr.strip()}")
    return json.loads(r.stdout or "{}")


def prefixes(count):
    base = ipaddress.ip_network("198.18.0.0/15")
    if count > base.num_addresses - 2:
        sys.exit(f"--count at most {base.num_addresses - 2}")
    first = int(base.network_address) + 1
    return [f"{ipaddress.ip_address(first + i)}/32" for i in range(count)]


def load(args):
    routes = [{"prefix": p, "next_hop": NEXT_HOP[4], "communities": [BLOCK_COMMUNITY_U32]}
              for p in prefixes(args.count)]
    t0 = time.time()
    r = grpcurl("pathvector.v1.OriginationService/OriginateRoutes", {"routes": routes})
    print(f"originated {r.get('count', 0)} routes in {time.time() - t0:.2f}s (wall, docker run included)")


def unload(args):
    t0 = time.time()
    r = grpcurl("pathvector.v1.OriginationService/WithdrawOriginatedRoutes",
                {"prefixes": prefixes(args.count)})
    print(f"withdrew {r.get('count', 0)} routes in {time.time() - t0:.2f}s (wall, docker run included)")


def rpc(argv):
    env = dict(os.environ, PATHVECTOR_ADDRESS=ADDRESS)
    t0 = time.time()
    r = subprocess.run([CLI, *argv], capture_output=True, text=True, env=env, timeout=30)
    t1 = time.time()
    if r.returncode != 0:
        sys.exit(f"{CLI} {' '.join(argv)}: {r.stderr.strip()}")
    return t0, t1 - t0


def mark(dst, op, t):
    """Posts a mark. 503 (the exporter has not read the current run yet) is
    retried; it is late (409) once --settle has passed. Any other refusal
    raises."""
    body = json.dumps({"dst": dst, "op": op, "t": t}).encode()
    while True:
        req = urllib.request.Request(f"{PROBE}/mark", data=body, method="POST",
                                     headers={"Content-Type": "application/json"})
        try:
            with urllib.request.urlopen(req, timeout=5) as resp:
                resp.read()
                return
        except urllib.error.HTTPError as e:
            if e.code != 503:
                raise
        time.sleep(0.05)


def pct(xs, q):
    xs = sorted(xs)
    return xs[min(len(xs) - 1, max(0, round(q * len(xs) + 0.5) - 1))] if xs else float("nan")


def cycles(args):
    family = 6 if ":" in args.dst else 4
    prefix = f"{args.dst}/{128 if family == 6 else 32}"
    start = time.time()
    rpcs = {"block": [], "unblock": []}
    for i in range(args.n):
        t, d = rpc(["route", "originate", prefix, "--next-hop", NEXT_HOP[family],
                    "--community", BLOCK_COMMUNITY])
        mark(args.dst, "block", t)
        rpcs["block"].append(d)
        time.sleep(args.hold)
        t, d = rpc(["route", "withdraw", prefix])
        mark(args.dst, "unblock", t)
        rpcs["unblock"].append(d)
        time.sleep(args.gap)
        if args.verbose:
            print(f"cycle {i + 1}/{args.n}", file=sys.stderr)
    # Every mark is judged once its window is final; the last unblock's once
    # its first delivered probe is.
    deadline = time.monotonic() + args.wait
    while True:
        with urllib.request.urlopen(f"{PROBE}/cycles?since={start}", timeout=5) as resp:
            rows = [r for r in json.load(resp) if r["dst"] == args.dst]
        if len(rows) >= 2 * args.n or time.monotonic() > deadline:
            break
        time.sleep(0.5)
    out = {"dst": args.dst, "cycles": args.n, "start": start, "end": time.time(),
           "judged": len(rows)}
    for op in ("block", "unblock"):
        xs = [r["latency"] for r in rows if r["op"] == op and r["latency"] is not None]
        out[op] = {"resolved": len(xs), "p50": pct(xs, 0.5), "p99": pct(xs, 0.99),
                   "max": max(xs, default=float("nan")),
                   "mean": statistics.fmean(xs) if xs else float("nan"),
                   "rpc_p50": pct(rpcs[op], 0.5), "rpc_max": max(rpcs[op], default=float("nan"))}
    print(json.dumps(out, indent=2 if args.pretty else None))


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    for name in ("load", "unload"):
        s = sub.add_parser(name)
        s.add_argument("--count", type=int, default=3000)
    c = sub.add_parser("cycles")
    c.add_argument("--n", type=int, default=50)
    c.add_argument("--hold", type=float, default=0.5)
    c.add_argument("--gap", type=float, default=0.5)
    c.add_argument("--dst", default="203.0.113.10")
    c.add_argument("--wait", type=float, default=30.0,
                   help="seconds to wait for every mark to be judged")
    c.add_argument("--pretty", action="store_true")
    c.add_argument("--verbose", action="store_true")
    args = ap.parse_args()
    {"load": load, "unload": unload, "cycles": cycles}[args.cmd](args)


if __name__ == "__main__":
    main()
