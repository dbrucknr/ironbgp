#!/usr/bin/env python3
"""Measures how XRd absorbs a full table from ironbgpd, and how long an
urgent block takes to be installed meanwhile. Runs on the host, against the
deployed xrd lab (README.md).

    measure.py absorb --count 100000 --out DIR [--interval 1.0]
    measure.py idle --n 40 --out DIR          urgent blocks with no table load

`absorb` takes one table size through these steps:

1. Shuts the router's session to `bulk` (XR `neighbor ... shutdown`), and
   waits until the router holds no route from it.
2. Tops up `bulk`'s originated table to --count /32s from --range (default
   100.64.0.0/10, RFC 6598), each with the lab block community 64496:666 so
   that the router accepts it. Routes already originated are kept, so the
   sizes are best run in increasing order.
3. Starts the session again (`no shutdown`) and, from then until the router
   has absorbed the table, every --interval seconds originates one urgent /32,
   alternately on `bulk` (the same session as the table) and on `urgent`
   (a second session). The table's routes and the blocks are told apart by
   prefix: blocks come from 198.18.0.0/16 (on `bulk`) and 198.19.0.0/16 (on
   `urgent`), RFC 2544.
4. Throughout, polls the router's counts (`show bgp ipv4 unicast summary`,
   `show route ipv4 summary`, `show cef ipv4 summary`) and samples the
   router container's CPU and memory from its cgroup, every --poll seconds.
5. When the table is absorbed and the blocks have stopped, waits until the
   router holds exactly the table plus every block, then reads each block's
   own timestamps from the router: BGP `Last Modified`, RIB `Installed`, CEF
   `Updated` (each to the millisecond, on the host's clock, which the router
   container shares). A block's latency at each stage is that timestamp minus
   the host time just before its RPC was sent. Then it withdraws the blocks
   and checks the router no longer holds them.

The verdicts come from the router alone: ironbgpd's RPC is the driver and
its view counts for nothing. A block the router does not hold, a count that
never reaches its target, or a CLI answer that does not parse stops the run
with the reason and exit status 1; it is never reported as a latency.

Everything goes to --out: the raw CLI answers each verdict came from
(`router/`), polls.jsonl, resources.jsonl, blocks.json, result.json.
"""

import argparse
import importlib.util
import ipaddress
import json
import os
import re
import subprocess
import sys
import threading
import time
from datetime import datetime, timezone

HERE = os.path.dirname(os.path.abspath(__file__))
ROUTER = "clab-ironbgp-xrd-router"
NEIGHBORS = {"bulk": "198.51.100.2", "urgent": "198.51.100.3"}
API = {name: f"http://{addr}:51200" for name, addr in NEIGHBORS.items()}
METRICS = {name: f"http://{addr}:9179/metrics" for name, addr in NEIGHBORS.items()}
BLOCK_RANGE = {"bulk": "198.18.0.0/16", "urgent": "198.19.0.0/16"}
COMMUNITY = "64496:666"
CLI = os.environ.get("IRONBGP_XRD_CLI", "ironbgp")

# burst.py (lab/common/hosts, the labs' loader) does the batched OriginateRoutes RPCs,
# splitting any request ironbgpd refuses as too large.
os.environ.setdefault("IRONBGP_ADDRESS", API["bulk"])
os.environ.setdefault("IRONBGP_OBS_MGMT_NET", "ironbgp-xrd-mgmt")
sys.dont_write_bytecode = True  # no __pycache__ in the checkout
_spec = importlib.util.spec_from_file_location("burst", os.path.join(HERE, "../common/hosts/burst.py"))
burst = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(burst)


class Stop(Exception):
    """The run cannot go on; the message says why."""


def now():
    return time.time()


# ── the router ────────────────────────────────────────────────────────────


def xr(cmd, timeout=120):
    r = subprocess.run(["docker", "exec", ROUTER, "/pkg/bin/xr_cli", cmd],
                       capture_output=True, text=True, timeout=timeout)
    if r.returncode != 0:
        raise Stop(f"xr_cli {cmd!r}: exit {r.returncode}: {r.stderr.strip()}")
    return r.stdout


def xr_config(lines):
    """Applies configuration lines and commits, with XR's ZTP helper."""
    script = "source /pkg/bin/ztp_helper.sh && xrapply_string " + json.dumps("\n".join(lines) + "\n")
    r = subprocess.run(["docker", "exec", ROUTER, "bash", "-c", script],
                       capture_output=True, text=True, timeout=120)
    if r.returncode != 0 or "error" in r.stdout.lower():
        raise Stop(f"configuration {lines}: {r.stdout.strip()} {r.stderr.strip()}")


def set_shutdown(neighbor, shut):
    xr_config(["router bgp 64497", f" neighbor {neighbor}", " shutdown" if shut else " no shutdown"])


def parse_summary(text):
    """{neighbor: (state or None, prefixes received or None)} from
    `show bgp ipv4 unicast summary`: the last column is either a count
    (Established) or a state name."""
    out = {}
    for line in text.splitlines():
        f = line.split()
        if len(f) >= 10 and f[0] in NEIGHBORS.values():
            last = " ".join(f[9:])
            out[f[0]] = ("Established", int(last)) if last.isdigit() else (last, None)
    return out


def parse_rib(text):
    """(BGP routes, all routes) in `show route ipv4 summary`."""
    m = re.search(r"^bgp 64497\s+(\d+)\s+(\d+)\s+(\d+)", text, re.M)
    t = re.search(r"^Total\s+(\d+)\s+(\d+)\s+(\d+)", text, re.M)
    if not (m and t):
        raise Stop(f"`show route ipv4 summary` has no bgp or Total line:\n{text}")
    return int(m.group(1)), int(t.group(1))


def parse_cef_rib(text):
    """Routes CEF holds from the RIB (`N rib` in `show cef ipv4 summary`)."""
    m = re.search(r"^\s*(\d+) rib, \d+ lsd", text, re.M)
    if not m:
        raise Stop(f"`show cef ipv4 summary` has no rib count:\n{text}")
    return int(m.group(1))


def counts():
    """One poll of the router. Returns the host times around it and the
    counts. `cef_bgp` is CEF's routes from the RIB less the RIB's routes
    that are not BGP's (connected, local): BGP routes in CEF. CEF trails the
    RIB, on withdrawal as on installation, so a RIB with no BGP route does
    not mean CEF has none."""
    t0 = now()
    s = parse_summary(xr("show bgp ipv4 unicast summary"))
    rib, rib_total = parse_rib(xr("show route ipv4 summary"))
    cef = parse_cef_rib(xr("show cef ipv4 summary"))
    return {"t0": t0, "t1": now(), "sessions": s, "rib_bgp": rib, "rib_total": rib_total,
            "cef_rib": cef, "cef_bgp": cef - (rib_total - rib)}


XR_TIME = re.compile(r"([A-Z][a-z]{2}\s+\d+ \d\d:\d\d:\d\d\.\d{3})")


def xr_time(stamp, year):
    """An XR timestamp (`Mon dd hh:mm:ss.mmm`, UTC) as epoch seconds."""
    return datetime.strptime(f"{year} {' '.join(stamp.split())}", "%Y %b %d %H:%M:%S.%f") \
        .replace(tzinfo=timezone.utc).timestamp()


def session_up_time(neighbor, after, year, out):
    """When the router logged the session up (its ADJCHANGE syslog
    message, to the millisecond), the last such message after `after`."""
    text = xr("show logging last 500")
    with open(os.path.join(out, "router", "logging_at_judgement.txt"), "w") as f:
        f.write(text)
    ups = [xr_time(m.group(1), year) for m in re.finditer(
        r"CPU0:" + XR_TIME.pattern + r" UTC: bgp\[\d+\]: %ROUTING-BGP-5-ADJCHANGE : neighbor "
        + re.escape(neighbor) + r" Up", text)]
    ups = [t for t in ups if t >= after]
    if not ups:
        raise Stop(f"the router logged no session up for {neighbor} after the no-shutdown")
    return ups[-1]


def route_times(prefix, year):
    """RIB `Installed` and CEF `Updated` of one table route, and the raw text."""
    rib = xr(f"show route ipv4 {prefix} detail")
    cef = xr(f"show cef ipv4 {prefix} detail")
    m_rib = re.search(r"Installed " + XR_TIME.pattern, rib)
    m_cef = re.search(r"^\s*Updated " + XR_TIME.pattern, cef, re.M)
    if not (m_rib and m_cef):
        raise Stop(f"{prefix}: not installed in the router's RIB and CEF")
    return xr_time(m_rib.group(1), year), xr_time(m_cef.group(1), year), rib + cef


def table_profile(n, within, samples, t_up, year, out):
    """RIB and CEF times of `samples` table routes, evenly spaced by index
    from the first to the last, as seconds after the session came up: the
    shape of the absorption, from the router's own clock. The latest of them
    is a lower bound on when the table was complete; the polls give the
    upper bound."""
    rdir = os.path.join(out, "router", "table")
    os.makedirs(rdir, exist_ok=True)
    first = int(ipaddress.ip_network(within).network_address) + 1
    idx = sorted({round(i * (n - 1) / max(1, samples - 1)) for i in range(samples)})
    rows = []
    for i in idx:
        prefix = f"{ipaddress.ip_address(first + i)}/32"
        rib, cef, text = route_times(prefix, year)
        with open(os.path.join(rdir, prefix.replace("/", "_") + ".txt"), "w") as f:
            f.write(text)
        if rib < t_up - 0.001 or cef < rib - 0.002:
            raise Stop(f"{prefix}: router times out of order: up {t_up:.3f} rib {rib:.3f} "
                       f"cef {cef:.3f}")
        rows.append({"index": i, "prefix": prefix, "rib_s": rib - t_up, "cef_s": cef - t_up})
    write(out, "table_profile.json", rows)
    return {"samples": len(rows), "rib_last_s": max(r["rib_s"] for r in rows),
            "cef_last_s": max(r["cef_s"] for r in rows),
            "rib_median_s": pct([r["rib_s"] for r in rows], .5),
            "cef_median_s": pct([r["cef_s"] for r in rows], .5)}


def block_times(prefix, year, keep):
    """The router's own times for one block: BGP Last Modified, RIB
    Installed, CEF Updated. Stops the run if the router does not hold the
    block as a best BGP route via Null0 with the block community."""
    bgp = xr(f"show bgp ipv4 unicast {prefix}")
    rib = xr(f"show route ipv4 {prefix} detail")
    cef = xr(f"show cef ipv4 {prefix} detail")
    keep(prefix, bgp + rib + cef)
    m_bgp = re.search(r"Last Modified: " + XR_TIME.pattern, bgp)
    m_rib = re.search(r"Installed " + XR_TIME.pattern, rib)
    m_cef = re.search(r"^\s*Updated " + XR_TIME.pattern, cef, re.M)
    if not (m_bgp and "best" in bgp and f"Community: {COMMUNITY}" in bgp):
        raise Stop(f"{prefix}: not a best BGP route with {COMMUNITY} on the router")
    if not (m_rib and "via Null0" in rib):
        raise Stop(f"{prefix}: not in the router's RIB via Null0")
    if not (m_cef and "null0 adjacency" in cef):
        raise Stop(f"{prefix}: not in the router's CEF with a null0 adjacency")
    return {k: xr_time(m.group(1), year) for k, m in
            (("bgp", m_bgp), ("rib", m_rib), ("cef", m_cef))}


# ── the speakers ──────────────────────────────────────────────────────────


def originated(name):
    """ironbgpd's own count of originated routes (a precondition, not a
    verdict)."""
    import urllib.request
    with urllib.request.urlopen(METRICS[name], timeout=5) as r:
        for line in r.read().decode().splitlines():
            if line.startswith('ironbgpd_bgp_originated_routes{afi="ipv4"}'):
                return int(float(line.split()[-1]))
    raise Stop(f"{name}: no ironbgpd_bgp_originated_routes")


def rpc(name, argv):
    t = now()
    r = subprocess.run([CLI, "--address", API[name], *argv], capture_output=True, text=True,
                       timeout=30)
    if r.returncode != 0:
        raise Stop(f"{name}: {CLI} {' '.join(argv)}: {r.stderr.strip()}")
    return t, now() - t


# Negative controls (`idle --control`): each must stop the run.
#   no-community  blocks are sent without the block community, so the router
#                 drops them: the block oracle must find them missing.
#   late-clock    each RPC time is recorded 1 s later than it was, so the
#                 router's install time reads before the RPC: the time-order
#                 check must catch it.
CONTROL = None
# The check each negative control must make the run stop on.
CONTROL_REASON = {"no-community": f"not a best BGP route with {COMMUNITY}",
                  "late-clock": "router times out of order"}
# Blocks originated and not withdrawn yet, withdrawn if the run stops.
LIVE = set()
# Every origination worker, stopped before LIVE is withdrawn.
WORKERS = []


def originate_block(name, prefix):
    argv = ["route", "originate", prefix, "--next-hop", NEIGHBORS[name]]
    if CONTROL != "no-community":
        argv += ["--community", COMMUNITY]
    LIVE.add((name, prefix))
    t, d = rpc(name, argv)
    return (t + 1.0 if CONTROL == "late-clock" else t), d


def top_up(count, within):
    have = originated("bulk")
    base = ipaddress.ip_network(within)
    if count > base.num_addresses - 2:
        raise Stop(f"--count at most {base.num_addresses - 2} in {base}")
    first = int(base.network_address) + 1
    todo = [{"prefix": f"{ipaddress.ip_address(first + i)}/32", "next_hop": NEIGHBORS["bulk"],
             "communities": [burst.BLOCK_COMMUNITY_U32]} for i in range(have, count)]
    if todo:
        t = now()
        n, rpcs = burst.batched("ironbgp.v1.OriginationService/OriginateRoutes", "routes",
                                todo, 10000)
        print(f"bulk: originated {n} more routes ({rpcs} requests, {now() - t:.1f} s)",
              file=sys.stderr)
    have = originated("bulk")
    if have != count:
        raise Stop(f"bulk originates {have} routes, wanted {count} (withdraw, or redeploy)")


# ── the container's resources ─────────────────────────────────────────────


def cgroup_dir(container):
    cid = subprocess.run(["docker", "inspect", "-f", "{{.Id}}", container], capture_output=True,
                         text=True, check=True).stdout.strip()
    for d in (f"/sys/fs/cgroup/system.slice/docker-{cid}.scope", f"/sys/fs/cgroup/docker/{cid}"):
        if os.path.isdir(d):
            return d
    raise Stop(f"no cgroup directory for {container}")


def read_kv(path):
    with open(path) as f:
        return {k: int(v) for k, v in (line.split() for line in f if len(line.split()) == 2)}


TICK = os.sysconf("SC_CLK_TCK")


def processes(cg):
    """{comm: CPU seconds} summed over the cgroup's processes, and their RSS."""
    cpu, rss = {}, {}
    # XRd runs systemd, which puts XR's processes in child cgroups.
    pids = []
    for d, _, files in os.walk(cg):
        if "cgroup.procs" in files:
            try:
                with open(os.path.join(d, "cgroup.procs")) as f:
                    pids += [p.strip() for p in f if p.strip()]
            except OSError:
                continue
    for pid in pids:
        try:
            with open(f"/proc/{pid}/stat") as f:
                s = f.read()
            with open(f"/proc/{pid}/statm") as f:
                pages = int(f.read().split()[1])
        except OSError:
            continue
        comm = s[s.index("(") + 1:s.rindex(")")]
        f = s[s.rindex(")") + 2:].split()
        cpu[comm] = cpu.get(comm, 0) + (int(f[11]) + int(f[12])) / TICK
        rss[comm] = rss.get(comm, 0) + pages * os.sysconf("SC_PAGE_SIZE")
    return cpu, rss


def sample(cg):
    st = read_kv(f"{cg}/cpu.stat")
    mem = read_kv(f"{cg}/memory.stat")
    with open(f"{cg}/memory.current") as f:
        current = int(f.read())
    huge = 0
    if os.path.exists(f"{cg}/hugetlb.2MB.current"):
        with open(f"{cg}/hugetlb.2MB.current") as f:
            huge = int(f.read())
    cpu, rss = processes(cg)
    with open("/proc/loadavg") as f:
        load1 = float(f.read().split()[0])
    return {"t": now(), "cpu_usec": st["usage_usec"], "mem_current": current,
            "mem_anon": mem.get("anon", 0), "mem_file": mem.get("file", 0), "hugetlb": huge,
            "host_load1": load1, "proc_cpu": cpu, "proc_rss": rss}


class Sampler(threading.Thread):
    def __init__(self, path, period):
        super().__init__(daemon=True)
        self.cg = cgroup_dir(ROUTER)
        self.path, self.period, self.done = path, period, threading.Event()
        self.rows, self.error = [], None

    def run(self):
        try:
            with open(self.path, "a") as out:
                while not self.done.is_set():
                    row = sample(self.cg)
                    self.rows.append(row)
                    out.write(json.dumps(row) + "\n")
                    out.flush()
                    self.done.wait(self.period)
        except Exception as e:  # reported by the caller
            self.error = e


# ── the runs ──────────────────────────────────────────────────────────────


def wait_for(what, pred, timeout, poll, log=None):
    end = time.monotonic() + timeout
    while True:
        c = counts()
        if log:
            log(c)
        if pred(c):
            return c
        if time.monotonic() > end:
            raise Stop(f"{what}: not within {timeout} s; last {c}")
        time.sleep(poll)


def established(c, who):
    return c["sessions"].get(NEIGHBORS[who], (None,))[0] == "Established"


class Blocks(threading.Thread):
    """Originates one block every `interval` s, alternating sessions, until
    stopped. Clearing `go` pauses it after the block in flight, if any."""

    def __init__(self, interval, offset):
        super().__init__(daemon=True)
        WORKERS.append(self)
        self.interval, self.done = interval, threading.Event()
        self.sent, self.error, self.next = [], None, {"bulk": offset, "urgent": offset}
        self.go = threading.Event()
        self.go.set()

    def run(self):
        order = ["bulk", "urgent"]
        try:
            i = 0
            while not self.done.is_set():
                if not self.go.wait(0.05):
                    continue
                name = order[i % 2]
                net = ipaddress.ip_network(BLOCK_RANGE[name])
                self.next[name] += 1
                if self.next[name] >= net.num_addresses - 1:
                    # Past the range it would land in the other session's.
                    raise Stop(f"--offset leaves {name}'s block range {net}")
                prefix = f"{net.network_address + self.next[name]}/32"
                t, d = originate_block(name, prefix)
                self.sent.append({"session": name, "prefix": prefix, "t_rpc": t, "rpc_s": d})
                i += 1
                self.done.wait(self.interval)
        except Exception as e:
            self.error = e


def urgent_present():
    """The urgent routes the router holds now, per layer: `bgp`, received
    from `bulk` (its block range); `rib`, from either speaker. CEF cannot be
    asked by prefix range, so `cef` is the RIB's count: CEF is filled from
    the RIB, and urgent routes are only added while a table loads, so CEF
    never holds more of them than the RIB."""
    m = re.search(r"Processed (\d+) prefixes",
                  xr(f"show bgp ipv4 unicast {BLOCK_RANGE['bulk']} longer-prefixes"))
    both = ipaddress.ip_network(BLOCK_RANGE["bulk"]).supernet()
    assert ipaddress.ip_network(BLOCK_RANGE["urgent"]).subnet_of(both)
    text = xr(f"show route ipv4 longer-prefixes {both}")
    rib = sum(1 for line in text.splitlines()
              if re.match(r"B\S*\s+\S+/32\s", line)
              and ipaddress.ip_network(line.split()[1]).subnet_of(both))
    return {"bgp": int(m.group(1)) if m else 0, "rib": rib, "cef": rib}


NO_URGENT = {"bgp": 0, "rib": 0, "cef": 0}


def bracketed(poll, urgent, give_up):
    """A poll and the urgent routes it counted: `urgent()` read before and
    after `poll()`, retried until both reads agree. The router only adds
    urgent routes while a table loads, so equal reads are what it held
    throughout the poll. `give_up()` is true when it is time to stop trying.
    Urgent origination should be paused, or the reads seldom agree."""
    while True:
        before = urgent()
        c = poll()
        after = urgent()
        if before == after:
            return c, before
        if give_up():
            raise Stop(f"urgent routes kept arriving during the poll ({before} then {after})")


def layers_at_size(first, c, n):
    """The layers not yet complete whose count, urgent routes included, has
    reached `n`: those that may hold the table."""
    rcvd = c["sessions"].get(NEIGHBORS["bulk"], (None, None))[1] or 0
    return [key for key, count in (("bgp", rcvd), ("rib", c["rib_bgp"]),
                                   ("cef", c["cef_bgp"]))
            if first[key] is None and count >= n]


# Layers whose urgent count `urgent_present` reads exactly; CEF's is the
# RIB's, at least CEF's own.
URGENT_EXACT = ("bgp", "rib")


def advance(first, lower, c, n, urgent):
    """Records in `first` each milestone poll `c` shows reached for the first
    time, as (lower, upper) bounds: `lower[key]`, the start of the latest
    poll that proved the layer incomplete (a poll reads its counts one after
    another, so a layer can complete while a later one is read), and the end
    of this poll. A poll that does not show a layer complete moves its
    `lower` only if it proves the layer incomplete.

    The router's counts include the urgent routes: `bulk`'s received count
    its own, the RIB's and CEF's both speakers'. A layer holds the table only
    when its count less the urgent routes it held (`urgent[layer]`) is at
    least `n`. For CEF that is an upper bound, the RIB's: a poll it rejects
    proves CEF incomplete only if CEF's count is short of `n` even with no
    urgent route. Pass `NO_URGENT` only for a poll in which no layer has
    reached `n` (`layers_at_size`)."""
    st, rcvd = c["sessions"].get(NEIGHBORS["bulk"], (None, None))
    if first["established"] is None:
        if st == "Established":
            first["established"] = (lower["established"], c["t1"])
        else:
            lower["established"] = c["t0"]
    for key, count in (("bgp", rcvd or 0), ("rib", c["rib_bgp"]), ("cef", c["cef_bgp"])):
        if first[key] is not None:
            continue
        if count - urgent[key] >= n:
            first[key] = (lower[key], c["t1"])
        elif count - (urgent[key] if key in URGENT_EXACT else 0) < n:
            lower[key] = c["t0"]
    return first


def idle_caught_up(c, base, sent):
    """Whether the router holds, on every layer, what it held at `base` plus
    every urgent route in `sent` (blocks whose origination succeeded)."""
    nb = sum(1 for b in sent if b["session"] == "bulk")
    nu = len(sent) - nb
    return (c["sessions"].get(NEIGHBORS["bulk"], (None, None))[1]
            == (base["sessions"][NEIGHBORS["bulk"]][1] or 0) + nb
            and c["sessions"].get(NEIGHBORS["urgent"], (None, None))[1]
            == (base["sessions"][NEIGHBORS["urgent"]][1] or 0) + nu
            and c["rib_bgp"] == base["rib_bgp"] + nb + nu
            and c["cef_bgp"] == base["cef_bgp"] + nb + nu)


def idle_accepted(sent, control):
    """The blocks the router should accept. Under `no-community` none: its
    policy drops a route without the block community."""
    return [] if control == "no-community" else sent


def control_verdict(control, stopped):
    """A negative control's outcome: (exit status, message). It passes only
    when the run stopped (`stopped`, the reason, or None) on the check the
    control breaks, not on another, and not by completing."""
    want = CONTROL_REASON[control]
    if stopped is not None and want in stopped:
        return 0, f"control {control} passed: stopped on {want!r}: {stopped}"
    return 1, (f"control {control} FAILED: wanted a stop on {want!r}, got "
               + (repr(stopped) if stopped is not None else "a completed run"))


def layers_agree(c):
    """Every route the router received is in its RIB and CEF."""
    return sum(v[1] or 0 for v in c["sessions"].values()) == c["rib_bgp"] == c["cef_bgp"]


def pct(xs, q):
    xs = sorted(xs)
    return xs[min(len(xs) - 1, max(0, round(q * len(xs) + 0.5) - 1))] if xs else None


def judge_blocks(sent, out, year, window=None):
    rdir = os.path.join(out, "router", "blocks")
    os.makedirs(rdir, exist_ok=True)

    def keep(prefix, text):
        with open(os.path.join(rdir, prefix.replace("/", "_") + ".txt"), "w") as f:
            f.write(text)

    rows = []
    for b in sent:
        ts = block_times(b["prefix"], year, keep)
        # BGP's `Last Modified` is kept but not judged: XR stamps it from a
        # clock far coarser than its format (every value in a run has the
        # same fraction of a second), so it can read before the RPC was sent. The
        # RIB and CEF times are to the millisecond; a RIB time before the
        # RPC, or a CEF time before the RIB's, would mean they are not
        # either, and stops the run.
        if not b["t_rpc"] <= ts["rib"] + 0.001 <= ts["cef"] + 0.002:
            raise Stop(f"{b['prefix']}: router times out of order: RPC {b['t_rpc']:.3f}, {ts}")
        rows.append({**b, **{f"{k}_s": ts[k] - b["t_rpc"] for k in ("rib", "cef")},
                     "router": ts})
    # With a window (the session's up time to the last sampled table route's
    # CEF time), only blocks sent inside it are summarised: a block on
    # `bulk` sent before the session was up waited for the session, and one
    # sent after the table was in waited for nothing.
    for r in rows:
        r["in_window"] = window is None or window[0] <= r["t_rpc"] <= window[1]
    summary = {}
    for name in NEIGHBORS:
        mine = [r for r in rows if r["session"] == name and r["in_window"]]
        summary[name] = {"n": len(mine)}
        for stage in ("rib_s", "cef_s"):
            xs = [r[stage] for r in mine]
            summary[name][stage] = {"p50": pct(xs, .5), "p99": pct(xs, .99),
                                    "max": max(xs) if xs else None,
                                    "min": min(xs) if xs else None}
    return rows, summary


def withdraw_blocks(sent):
    for b in sent:
        rpc(b["session"], ["route", "withdraw", b["prefix"]])
        LIVE.discard((b["session"], b["prefix"]))


def write(out, name, obj):
    with open(os.path.join(out, name), "w") as f:
        json.dump(obj, f, indent=2)


def absorb(args):
    out = args.out
    os.makedirs(os.path.join(out, "router"), exist_ok=True)
    polls = open(os.path.join(out, "polls.jsonl"), "a")

    def log(c):
        polls.write(json.dumps(c) + "\n")
        polls.flush()

    year = datetime.now(timezone.utc).year
    c = counts()
    if not established(c, "urgent"):
        raise Stop(f"urgent's session is not Established on the router: {c}")
    if originated("urgent") != 0:
        raise Stop("urgent originates routes; `measure.py clear` withdraws them")

    print("shutting the router's session to bulk", file=sys.stderr)
    set_shutdown(NEIGHBORS["bulk"], True)
    wait_for("router empty of bulk's routes, in the RIB and in CEF",
             lambda c: not established(c, "bulk") and c["rib_bgp"] == 0 and c["cef_bgp"] == 0,
             600, 1, log)

    top_up(args.count, args.range)
    n = args.count

    sampler = Sampler(os.path.join(out, "resources.jsonl"), args.poll)
    sampler.start()
    time.sleep(3 * args.poll)  # a few samples before the session starts
    blocks = Blocks(args.interval, args.offset)

    t_start = now()
    set_shutdown(NEIGHBORS["bulk"], False)
    t_cmd = now()
    # Blocks start with the session; only those sent while the router was
    # absorbing the table are judged as such (judge_blocks).
    blocks.start()
    first = {"established": None, "bgp": None, "rib": None, "cef": None}
    lower = dict.fromkeys(first, t_start)
    deadline = time.monotonic() + args.timeout
    while True:
        c = counts()
        log(c)
        urgent = NO_URGENT
        if layers_at_size(first, c, n):
            # A layer may hold the table: its count includes urgent routes,
            # so count those it held. Paused, so they stop arriving; resumed
            # unless the table is complete on every layer.
            blocks.go.clear()
            c, urgent = bracketed(counts, urgent_present,
                                  lambda: time.monotonic() > deadline)
            log(dict(c, urgent=urgent))
        advance(first, lower, c, n, urgent)
        if all(first.values()):
            break
        if blocks.error:
            raise Stop(f"block RPC failed: {blocks.error}")
        if sampler.error:
            raise Stop(f"resource sampler failed: {sampler.error}")
        if time.monotonic() > deadline:
            raise Stop(f"table of {n} not absorbed within {args.timeout} s; last {c}")
        blocks.go.set()
        time.sleep(args.poll)
    # Only now, with the table complete on every layer, do urgent routes stop.
    blocks.done.set()
    blocks.join()
    if blocks.error:
        raise Stop(f"block RPC failed: {blocks.error}")
    sent = blocks.sent
    if not sent:
        raise Stop("no block was sent while the table was absorbed")
    nb = sum(1 for b in sent if b["session"] == "bulk")
    nu = len(sent) - nb
    # Exactly the table plus every block, on every layer, before judging.
    final = wait_for(
        "router holds the table and every block",
        lambda c: c["sessions"].get(NEIGHBORS["bulk"]) == ("Established", n + nb)
        and c["sessions"].get(NEIGHBORS["urgent"]) == ("Established", nu)
        and c["rib_bgp"] == n + nb + nu and c["cef_bgp"] == n + nb + nu,
        300, args.poll, log)
    time.sleep(3 * args.poll)
    sampler.done.set()
    sampler.join()
    for cmd in ("show bgp ipv4 unicast summary", "show route ipv4 summary",
                "show cef ipv4 summary", f"show bgp neighbor {NEIGHBORS['bulk']}",
                "show processes memory", "show processes cpu",
                "show logging last 200"):
        with open(os.path.join(out, "router", cmd.replace(" ", "_") + ".txt"), "w") as f:
            f.write(xr(cmd))

    t_up = session_up_time(NEIGHBORS["bulk"], t_start, year, out)
    profile = table_profile(n, args.range, args.samples, t_up, year, out)
    window = (t_up, t_up + profile["cef_last_s"])
    rows, summary = judge_blocks(sent, out, year, window)
    write(out, "blocks.json", rows)
    withdraw_blocks(sent)
    wait_for("router holds the table and no block",
             lambda c: c["rib_bgp"] == n and c["cef_bgp"] == n, 300, args.poll, log)

    res = sampler.rows
    during = [r for r in res if t_start <= r["t"] <= first["cef"][1]]
    cpu_s = (during[-1]["cpu_usec"] - during[0]["cpu_usec"]) / 1e6 if len(during) > 1 else None
    procs = {}
    if len(during) > 1:
        a, b = during[0]["proc_cpu"], during[-1]["proc_cpu"]
        procs = {k: round(b[k] - a.get(k, 0), 2) for k in b if b[k] - a.get(k, 0) >= 0.5}
    idle = [r for r in res if r["t"] < t_start]
    result = {
        "count": n, "router": ROUTER, "poll_s": args.poll, "interval_s": args.interval,
        "t_no_shutdown": [t_start, t_cmd],
        # Each milestone is bracketed: it happened after the poll before began
        # (lo) and by the end of the poll that saw it (hi). Seconds from the
        # no-shutdown command.
        "milestones_s": {k: [round(v[0] - t_start, 3), round(v[1] - t_start, 3)]
                         for k, v in first.items()},
        # The router's own time of the session coming up (syslog), and the
        # same milestones from it: the absorption proper.
        "session_up_s": round(t_up - t_start, 3),
        "absorb_from_up_s": {k: [round(max(0.0, v[0] - t_up), 3), round(v[1] - t_up, 3)]
                             for k, v in first.items() if k != "established"},
        "table_profile": profile,
        "final": final,
        "blocks": {"sent": len(sent), "summary": summary},
        "resources": {
            "cpu_s_during_absorb": cpu_s,
            "cpu_cores_mean_during_absorb": cpu_s / (during[-1]["t"] - during[0]["t"])
            if cpu_s else None,
            "cpu_s_by_process": dict(sorted(procs.items(), key=lambda kv: -kv[1])),
            "mem_current_idle": idle[-1]["mem_current"] if idle else None,
            "mem_current_peak": max(r["mem_current"] for r in res),
            "mem_anon_peak": max(r["mem_anon"] for r in res),
            "mem_current_end": res[-1]["mem_current"],
            "hugetlb": res[-1]["hugetlb"],
            "rss_top_end": dict(sorted(res[-1]["proc_rss"].items(), key=lambda kv: -kv[1])[:8]),
            "host_load1_max": max(r["host_load1"] for r in res),
        },
    }
    write(out, "result.json", result)
    print(json.dumps({"count": n, "session_up_s": result["session_up_s"],
                      "absorb_from_up_s": result["absorb_from_up_s"], "table_profile": profile,
                      "blocks": summary, "cpu_s": cpu_s,
                      "mem_peak_GiB": round(result["resources"]["mem_current_peak"] / 2**30, 2)},
                     indent=2))


def idle_blocks(args):
    """Blocks with nothing else happening: the floor to compare with."""
    os.makedirs(args.out, exist_ok=True)
    year = datetime.now(timezone.utc).year
    # What the router holds before any block: the target adds the blocks.
    base = wait_for("router settled before the blocks", layers_agree, 300, 0.5)
    blocks = Blocks(args.interval, args.offset)
    blocks.start()
    while len(blocks.sent) < args.n and not blocks.error:
        time.sleep(0.2)
    blocks.done.set()
    blocks.join()
    if blocks.error:
        raise Stop(f"block RPC failed: {blocks.error}")
    try:
        # Judged once the router holds every block sent, on every layer;
        # under `no-community`, none, so the run reaches the route oracle.
        accepted = idle_accepted(blocks.sent, CONTROL)
        wait_for("router holds every block", lambda c: idle_caught_up(c, base, accepted),
                 300, 0.5)
        rows, summary = judge_blocks(blocks.sent, args.out, year)
    finally:
        withdraw_blocks(blocks.sent)
    write(args.out, "blocks.json", rows)
    write(args.out, "result.json", {"blocks": {"sent": len(rows), "summary": summary}})
    print(json.dumps(summary, indent=2))


def clear(_args):
    """Withdraws every urgent route either speaker still originates (an
    interrupted run's), leaving `bulk`'s table."""
    for name, within in BLOCK_RANGE.items():
        net = ipaddress.ip_network(within)
        r = subprocess.run([CLI, "--address", API[name], "route", "list-originated"],
                           capture_output=True, text=True, timeout=600)
        if r.returncode != 0:
            raise Stop(f"{name}: list-originated: {r.stderr.strip()}")
        left = [f[0] for f in (line.split() for line in r.stdout.splitlines()[1:])
                if f and "/" in f[0] and ipaddress.ip_network(f[0]).subnet_of(net)]
        for prefix in left:
            rpc(name, ["route", "withdraw", prefix])
        print(f"{name}: withdrew {len(left)} urgent routes", file=sys.stderr)


def report(args):
    """A Markdown table of the absorb runs' result.json files, then the
    urgent routes of all runs of each size pooled by session."""
    runs = []
    for d in args.dirs:
        with open(os.path.join(d, "result.json")) as f:
            r = json.load(f)
        with open(os.path.join(d, "blocks.json")) as f:
            r["rows"] = json.load(f)
        runs.append(r)
    runs.sort(key=lambda r: r["count"])
    print("| Routes | Session up | BGP (polls) | RIB (polls) | CEF (polls) "
          "| RIB last sampled | CEF last sampled | XR CPU s | of it vpe_main | XR cores "
          "| XR memory idle → peak | top processes (CPU s) | host load (1 min, max) |")
    print("|---|---|---|---|---|---|---|---|---|---|---|---|---|")
    for r in runs:
        a, p, res = r["absorb_from_up_s"], r["table_profile"], r["resources"]
        procs = res["cpu_s_by_process"]
        top = ", ".join(f"{k} {v:.1f}" for k, v in list(procs.items())[:5] if k != "vpe_main")
        print(f"| {r['count']:,} | {r['session_up_s']:.1f} s "
              + "".join(f"| {a[k][0]:.1f}–{a[k][1]:.1f} s " for k in ("bgp", "rib", "cef"))
              + f"| {p['rib_last_s']:.2f} s | {p['cef_last_s']:.2f} s "
              f"| {res['cpu_s_during_absorb']:.1f} | {procs.get('vpe_main', float('nan')):.1f} "
              f"| {res['cpu_cores_mean_during_absorb']:.2f} "
              f"| {(res['mem_current_idle'] or 0) / 2**30:.2f} → "
              f"{res['mem_current_peak'] / 2**30:.2f} GiB | {top} "
              f"| {res['host_load1_max']:.1f} |")
    print()
    print("| Routes | Session | n | RIB p50 | RIB p99 | RIB max | CEF p50 | CEF p99 | CEF max |")
    print("|---|---|---|---|---|---|---|---|---|")
    for n in sorted({r["count"] for r in runs}):
        for name in NEIGHBORS:
            rows = [b for r in runs if r["count"] == n for b in r["rows"]
                    if b["session"] == name and b["in_window"]]
            ms = {s: [b[s] * 1000 for b in rows] for s in ("rib_s", "cef_s")}
            cells = "".join(f"| {pct(ms[s], q):.0f} ms " if rows else "| – "
                            for s in ("rib_s", "cef_s") for q in (.5, .99, 1.0))
            print(f"| {n:,} | {name} | {len(rows)} {cells}|")


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    a = sub.add_parser("absorb")
    a.add_argument("--count", type=int, required=True)
    a.add_argument("--range", default="100.64.0.0/10")
    a.add_argument("--out", required=True)
    a.add_argument("--interval", type=float, default=0.25,
                   help="seconds between urgent blocks (alternating sessions)")
    a.add_argument("--poll", type=float, default=0.25,
                   help="seconds between router polls (each poll also takes its own time)")
    a.add_argument("--samples", type=int, default=200,
                   help="table routes whose RIB and CEF times are read afterwards")
    a.add_argument("--timeout", type=float, default=3600)
    a.add_argument("--offset", type=int, default=0,
                   help="first block address offset in each block range")
    a.set_defaults(fn=absorb)
    i = sub.add_parser("idle")
    i.add_argument("--n", type=int, default=40)
    i.add_argument("--out", required=True)
    i.add_argument("--interval", type=float, default=1.0)
    i.add_argument("--offset", type=int, default=0)
    i.add_argument("--control", choices=["no-community", "late-clock"],
                   help="a negative control: the run must stop with the reason")
    i.set_defaults(fn=idle_blocks)
    sub.add_parser("clear").set_defaults(fn=clear)
    r = sub.add_parser("report")
    r.add_argument("dirs", nargs="+", help="absorb --out directories")
    r.set_defaults(fn=report)
    args = ap.parse_args()
    global CONTROL
    CONTROL = getattr(args, "control", None)
    status, stopped, cleanup_failed = 0, None, False
    try:
        args.fn(args)
    except (Stop, KeyboardInterrupt) as e:
        stopped = str(e) or "interrupted"
        print(f"measure.py: stopped: {stopped}", file=sys.stderr)
        status = 1
    except Exception as e:  # an unexpected failure is still cleaned up
        stopped = f"failed: {e!r}"
        print(f"measure.py: {stopped}", file=sys.stderr)
        status = 1
    finally:
        # Leave no block behind: the next run requires none. Stop every
        # origination worker first, and wait for its RPC in flight, so that
        # nothing is originated after the withdrawals below.
        for w in WORKERS:
            w.done.set()
            if w.ident is not None:
                w.join()
        for name, prefix in sorted(LIVE):
            try:
                rpc(name, ["route", "withdraw", prefix])
                LIVE.discard((name, prefix))
            except Exception as w:  # report, and go on with the rest
                cleanup_failed = True
                print(f"measure.py: could not withdraw {prefix} from {name}: {w}",
                      file=sys.stderr)
    if CONTROL:
        # A control's run is meant to stop; it passes if it stopped on the
        # check the control breaks.
        status, message = control_verdict(CONTROL, stopped)
        print(f"measure.py: {message}", file=sys.stderr)
    sys.exit(1 if cleanup_failed else status)


if __name__ == "__main__":
    main()
