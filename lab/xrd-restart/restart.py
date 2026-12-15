#!/usr/bin/env python3
"""Restarts ironbgpd, or resets its session from the router, and judges
what XRd did with its routes: from the router's counts, its RIB and CEF
timestamps, its log and its BGP trace. Runs on the host, against the deployed
xrd-restart lab (README.md). Issue #283.

    restart.py run --scenario NAME --count N --out DIR [--control NAME]
    restart.py report DIR...

The desired set is the table T (the first N /32s of 100.64.0.0/10) and the
new blocks W (100.120.1.0/24). Before the event the speaker originates T and
the obsolete blocks O (100.120.0.0/24) instead of W, and the router must hold
exactly T + O. The event (a stop and start of the speaker, or a reset from
the router) is the outage; the controller's replay after it, or its changes
during it, carry T + W. So every run also has a withdrawal (O) and a new
block (W) that fall inside the outage.

The verdicts come from the router alone:

- **kept or flushed:** every count poll of the router's RIB and CEF holds at
  least N BGP routes, and no route of T was installed again (the census of
  RIB entry ages and the sampled `Installed` times); otherwise the table was
  short at the router, and the polls bound when and for how long;
- **converged:** the router ends with exactly T + W in BGP, the RIB and CEF,
  no route of O and every route of W, and has received End-of-RIB from the
  speaker after the session came back (XR's BGP trace);
- **End-of-RIB:** when XR received it, against when the controller called
  CompleteReplay.

A planned restart (ironbgpd's contract, ADR-027), or a crash with
forwarding_state_after_crash (ADR-073, "store", or "replay" when the
controller completes in time, #569), fails the run if the
table was short or any route of T was installed again. The "replay"
scenarios also fail unless XR reports the Forwarding State bit they require. Otherwise retention
is recorded against the RFC's prediction, not judged: the router's
behaviour is the finding.
Everything goes to --out: the router's raw answers, polls.jsonl,
ranges.jsonl, result.json.
"""

import argparse
import concurrent.futures
import importlib.util
import ipaddress
import json
import os
import re
import shutil
import subprocess
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
SPEAKER = "clab-ironbgp-xrd-restart-speaker"
ROUTER = "clab-ironbgp-xrd-restart-router"
NEIGHBOR = "198.51.100.2"
API = f"{NEIGHBOR}:51200"
STATE = os.environ.get("IRONBGP_XRD_RESTART_STATE", "/tmp/ironbgp-xrd-restart")
GRPCURL = os.environ.get("IRONBGP_GRPCURL", "grpcurl")
COMMUNITY_U32 = 64496 << 16 | 666
TABLE = ipaddress.ip_network("100.64.0.0/10")
OBSOLETE = [f"100.120.0.{i}/32" for i in range(1, 255)]
NEW = [f"100.120.1.{i}/32" for i in range(1, 255)]
RANGES = "100.120.0.0/23"  # O and W together, for one RIB query
BATCH = 10000
WORKERS = 8

# The xrd lab's router helpers (one implementation of each oracle): the CLI,
# the count polls, XR's timestamps. Its module globals name its own lab's
# containers; they are set to this lab's below.
sys.dont_write_bytecode = True
os.environ.setdefault("IRONBGP_ADDRESS", f"http://{API}")
os.environ.setdefault("IRONBGP_OBS_MGMT_NET", "ironbgp-xrd-restart-mgmt")
_spec = importlib.util.spec_from_file_location("measure", os.path.join(HERE, "../xrd/measure.py"))
measure = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(measure)
measure.ROUTER = ROUTER
measure.NEIGHBORS = {"speaker": NEIGHBOR}
Stop, xr, now = measure.Stop, measure.xr, measure.now

# Speaker configurations. Every one lists IPv4 unicast for Graceful Restart
# (graceful_restart_time) and holds sessions for the controller's replay
# (replay_timeout, ADR-019, ADR-062).
GR_TIME = 120
REPLAY_TIMEOUT = 60
SLOW_REPLAY = 90  # the slow controller's replay, from first call to CompleteReplay
CONFIGS = {
    "withdraw": {"shutdown_mode": "withdraw", "fbit": False},
    "retain": {"shutdown_mode": "retain", "fbit": False},
    "retain-f": {"shutdown_mode": "retain", "fbit": True},
    # forwarding_state_after_crash (ADR-073, #282): F = 1 after any restart
    # whose start read the originated-route store intact.
    "retain-crash": {"shutdown_mode": "retain", "fbit": False, "crash": True},
    # forwarding_state_after_crash = "replay" (ADR-073 amendment, option 2,
    # #569): F = 1 after a crash only when the controller's CompleteReplay
    # released the replay hold before any session; a release by
    # replay_timeout gives F = 0.
    "retain-replay": {"shutdown_mode": "retain", "fbit": False, "crash": "replay"},
}

# predict: what RFC 4724 (as amended by RFC 8538) has the router do with T.
#   kept             retained throughout; stale routes replaced; O swept at End-of-RIB
#   flushed-at-stop  removed when the session ends: a NOTIFICATION ended it
#                    (RFC 4724 section 4: "the normal BGP procedures MUST be
#                    followed"; RFC 8538 changes that only where "N" was
#                    exchanged, and XR does not send it)
#   flushed-at-up    retained while down, removed when the session returns
#                    with the Forwarding State bit clear (RFC 4724 section 4.2)
# hard: the prediction is ironbgpd's contract (ADR-027, ADR-073), so a run that
# does not keep the table fails. Elsewhere the router's behaviour is recorded
# against the prediction: it is the finding, not an ironbgpd failure.
SCENARIOS = {
    "sigterm-withdraw": {"config": "withdraw", "event": "TERM", "pace": "normal",
                         "predict": "flushed-at-stop"},
    "sigterm-retain": {"config": "retain", "event": "TERM", "pace": "normal",
                       "predict": "flushed-at-up"},
    "sigkill": {"config": "retain-f", "event": "KILL", "pace": "normal",
                "predict": "flushed-at-up"},
    # A crash with forwarding_state_after_crash = "replay" (#569): the
    # controller completes its replay within replay_timeout, so the first
    # OPEN has F = 1 and RFC 4724 section 4.2 has the router keep the table;
    # O goes at End-of-RIB, which waits for CompleteReplay (ADR-062).
    "sigkill-replay": {"config": "retain-replay", "event": "KILL", "pace": "normal",
                       "predict": "kept", "hard": True, "fbit": True},
    # The same, but the controller is slower than replay_timeout: the
    # timeout releases the hold, so the first OPEN has F = 0 and the router
    # removes what is still stale when the session returns (section 4.2).
    "sigkill-replay-timeout": {"config": "retain-replay", "event": "KILL", "pace": "slow",
                               "predict": "flushed-at-up", "fbit": False},
    "planned": {"config": "retain-f", "event": "TERM", "pace": "normal", "predict": "kept",
                "hard": True},
    # A crash with forwarding_state_after_crash: the store gives F = 1, so
    # RFC 4724 section 4.2 has the router keep the table (ADR-073).
    "sigkill-retain": {"config": "retain-crash", "event": "KILL", "pace": "normal",
                       "predict": "kept", "hard": True},
    "sigkill-slow": {"config": "retain-f", "event": "KILL", "pace": "slow",
                     "predict": "flushed-at-up"},
    "planned-slow": {"config": "retain-f", "event": "TERM", "pace": "slow", "predict": "kept",
                     "hard": True},
    # XR resets the session: with a NOTIFICATION (Cease, Administrative
    # Reset), or, with `graceful`, by closing it as a restart would.
    # ironbgpd, still running, reopens with F = 1 (RFC 8538 section 4).
    "clear": {"config": "retain-f", "event": "clear", "pace": "none",
              "predict": "flushed-at-stop"},
    "clear-graceful": {"config": "retain-f", "event": "clear-graceful", "pace": "none",
                       "predict": "kept"},
}

# Negative controls: each breaks one thing, and the run must stop on the
# check it breaks. The stop reason must contain CONTROL_REASON[control].
#   short-replay   the controller leaves 1,000 routes of T out of its replay
#   keep-obsolete  the controller replays O as well (does not withdraw it)
#   no-complete    the controller never calls CompleteReplay
#   flap           withdraws one route of T, not a sampled one, after the
#                  session is back, and originates it again 2 s later
#   dip            the same with a tenth of T, again after 5 s
CONTROL_REASON = {"short-replay": "missing", "keep-obsolete": "obsolete",
                  "no-complete": "no End-of-RIB", "flap": "installed again",
                  "dip": "table short"}
CONTROL_SCENARIOS = {"planned", "sigkill-replay"}


def table(n):
    first = int(TABLE.network_address) + 1
    last = int(ipaddress.ip_address(OBSOLETE[0].split("/")[0]))
    if first + n > last:
        raise Stop(f"--count at most {last - first}")
    return [f"{ipaddress.ip_address(first + i)}/32" for i in range(n)]


def sampled(n, k=200):
    return sorted({round(i * (n - 1) / max(1, k - 1)) for i in range(k)})


# ── the speaker and the controller ───────────────────────────────────────


def grpc(method, request, timeout=300):
    r = subprocess.run([GRPCURL, "-plaintext", "-max-msg-sz", str(64 << 20), "-d", "@", API,
                        method], input=json.dumps(request), capture_output=True, text=True,
                       timeout=timeout)
    if r.returncode != 0:
        raise Stop(f"{method}: {r.stderr.strip()}")
    return json.loads(r.stdout or "{}")


def instance_id():
    try:
        r = grpc("ironbgp.v1.OriginationService/ListOriginatedRoutes", {"page_size": 1},
                 timeout=10)
    except (Stop, subprocess.TimeoutExpired):
        return None
    return r.get("daemonInstanceId")


def wait_instance(old, timeout=60):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        i = instance_id()
        if i and i != old:
            return i
        time.sleep(0.05)
    raise Stop(f"the speaker's API did not answer as a new process within {timeout} s")


def _batches(method, key, items):
    parts = [items[i:i + BATCH] for i in range(0, len(items), BATCH)]
    with concurrent.futures.ThreadPoolExecutor(WORKERS) as pool:
        done = sum(int(r.get("count", 0)) for r in
                   pool.map(lambda p: grpc(method, {key: p}), parts))
    if done != len(items):
        raise Stop(f"{method}: the speaker applied {done} of {len(items)}")


def originate(prefixes):
    _batches("ironbgp.v1.OriginationService/OriginateRoutes", "routes",
             [{"prefix": p, "next_hop": NEIGHBOR, "communities": [COMMUNITY_U32]}
              for p in prefixes])


def withdraw(prefixes):
    _batches("ironbgp.v1.OriginationService/WithdrawOriginatedRoutes", "prefixes",
             list(prefixes))


def complete_replay(iid):
    return grpc("ironbgp.v1.PeerService/CompleteReplay",
                {"daemon_instance_id": iid}).get("outcome")


def originated():
    import urllib.request
    with urllib.request.urlopen(f"http://{NEIGHBOR}:9179/metrics", timeout=5) as r:
        for line in r.read().decode().splitlines():
            if line.startswith('ironbgpd_bgp_originated_routes{afi="ipv4"}'):
                return int(float(line.split()[-1]))
    raise Stop("speaker: no ironbgpd_bgp_originated_routes")


def toml_value(v):
    """A setting that is either a boolean or a string (the mode of
    forwarding_state_after_crash) as TOML."""
    return str(v).lower() if isinstance(v, bool) else json.dumps(v)


def fbit_received(line):
    """What XR's `show bgp neighbor` says about the Forwarding State bit of
    the speaker's last OPEN: True (preserved), False (not), None (no line,
    or wording not recognised)."""
    if not line:
        return None
    low = line.lower()
    if re.search(r"\b(not|did not|didn't)\b.*preserv", low):
        return False
    if "preserved the forwarding state" in low:
        return True
    return None


def stale_time(neighbor):
    """XR's stale-path time for the neighbour, in seconds, from `show bgp
    neighbor` ("Stale path timeout time is 360 seconds"); None if absent."""
    m = re.search(r"Stale path timeout time is (\d+) seconds", neighbor)
    return int(m.group(1)) if m else None


def fbit_word(f):
    return {True: "1", False: "0"}.get(f, "?")


def config_text(name):
    c = CONFIGS[name]
    return f"""# Written by restart.py (lab/xrd-restart), configuration {name!r}.
# Lab values only: RFC 5398 AS numbers, RFC 5737 addresses.
[daemon]
local_as    = 64496
bgp_id      = "{NEIGHBOR}"
grpc_port   = 51200
fib_install = false
metrics_port    = 9179
metrics_address = "0.0.0.0"
# Plaintext and unauthenticated: lab only. Reflection lets grpcurl call it.
management = {{ address = "0.0.0.0", allow_insecure = true, reflection = true }}
graceful_restart_time = {GR_TIME}
# On the bind-mounted state directory, so it outlives the container's process.
restart_marker        = "/lab/restart-marker"
replay_timeout        = {REPLAY_TIMEOUT}
shutdown_mode         = "{c['shutdown_mode']}"
forwarding_state_after_restart = {str(c['fbit']).lower()}
forwarding_state_after_crash   = {toml_value(c.get('crash', False))}

[[peers]]
address            = "198.51.100.10"
remote_as          = 64497
import_default     = "reject"
export_default     = "accept"
connect_retry_time = 5
"""


def speaker_running():
    r = subprocess.run(["docker", "inspect", "-f", "{{.State.Running}}", SPEAKER],
                       capture_output=True, text=True, check=True)
    return r.stdout.strip() == "true"


def stop_speaker(signal):
    """Sends `signal` to ironbgpd (the container's process 1) and waits
    until it has exited. Returns (signal time, exit seen)."""
    t = now()
    subprocess.run(["docker", "kill", "-s", signal, SPEAKER], capture_output=True, check=True)
    end = time.monotonic() + 30
    while speaker_running():
        if time.monotonic() > end:
            raise Stop(f"ironbgpd did not exit within 30 s of SIG{signal}")
        time.sleep(0.02)
    return t, now()


def start_speaker():
    with open(os.path.join(STATE, "speaker", "ironbgpd.toml")) as f:
        text = f.read()
    t = now()
    subprocess.run(["docker", "start", SPEAKER], capture_output=True, check=True)
    with open(os.path.join(STATE, "started.toml"), "w") as f:
        f.write(text)
    return t


def running_config():
    try:
        with open(os.path.join(STATE, "started.toml")) as f:
            return f.read()
    except FileNotFoundError:
        return None


# ── the router ────────────────────────────────────────────────────────────


def xr_exec(cmd):
    """An exec command whose only answer is its absence of complaint:
    xr_cli exits 0 even when XR rejects the command, so a rejection would
    otherwise pass for a reset that never happened."""
    text = xr(cmd)
    if re.search(r"^% |showtech_helper error", text, re.M):
        raise Stop(f"the router rejected {cmd!r}: {text.strip()}")
    return text


def range_counts():
    """(routes of O, routes of W) in the router's RIB."""
    t0 = now()
    text = xr(f"show route ipv4 longer-prefixes {RANGES}")
    o = len(re.findall(r"^B\s+100\.120\.0\.\d+/32 ", text, re.M))
    w = len(re.findall(r"^B\s+100\.120\.1\.\d+/32 ", text, re.M))
    return {"t0": t0, "t1": now(), "o": o, "w": w}


def poll():
    c = measure.counts()
    state, pfx = c["sessions"].get(NEIGHBOR, (None, None))
    return {"t0": c["t0"], "t1": c["t1"], "state": state, "bgp": pfx,
            "rib": c["rib_bgp"], "cef": c["cef_bgp"]}


class Poller(threading.Thread):
    """Polls `fn` back to back until stopped, appending to `rows` and `path`."""

    def __init__(self, fn, path, period=0.0):
        super().__init__(daemon=True)
        self.fn, self.path, self.period = fn, path, period
        self.rows, self.error, self.done = [], None, threading.Event()

    def run(self):
        try:
            with open(self.path, "a") as out:
                while not self.done.is_set():
                    row = self.fn()
                    self.rows.append(row)
                    out.write(json.dumps(row) + "\n")
                    out.flush()
                    self.done.wait(self.period)
        except Exception as e:  # reported by the caller
            self.error = e

    def check(self):
        if self.error:
            raise Stop(f"router poll failed: {self.error}")

    def finish(self, until):
        """Stop polling at `until` and return every row, or stop the run if
        the poller failed or its rows do not reach `until` (less one period:
        a row may end while the poller waits). run() takes its rows only from
        here, so no caller can use them without these checks."""
        self.done.set()
        self.join()
        self.check()
        covered(self.rows, until - self.period)
        return list(self.rows)


def wait_for(cond, end, what, *observers, step=0.1):
    """Waits until `cond()` holds, stopping the run if an observer fails or
    the monotonic deadline `end` passes first."""
    while True:
        for o in observers:
            o.check()
        if cond():
            return
        if time.monotonic() > end:
            raise Stop(f"timed out waiting for {what}")
        time.sleep(step)


def covered(rows, until):
    """The polls after convergence must reach the end of the settling
    interval: a poller that stopped early leaves part of it unobserved."""
    if not rows or rows[-1]["t1"] < until:
        last = rows[-1]["t1"] if rows else None
        raise Stop(f"the polls did not cover the settling interval (last poll ended {last}, "
                   f"needed {until})")


ADJ = re.compile(r"CPU0:" + measure.XR_TIME.pattern +
                 r" UTC: bgp\[\d+\]: %ROUTING-BGP-5-ADJCHANGE(?:_DETAIL)? : neighbor "
                 + re.escape(NEIGHBOR) + r" (Up|Down)(.*)$", re.M)
TRACE = re.compile(r"^" + measure.XR_TIME.pattern + r" (\S+) \S+ \S+ (.*)$", re.M)
# XR BGP trace lines that tell what it did with the speaker's routes.
TRACE_KEYS = ("EOR rx-ed", "marked gr stale", "purge", "stale", "treewalk", "scoped walk",
              "reset", "established", "Ignoring GR cap", "forwarding", "restart")


LOG_ADJ = f'show logging | include "ADJCHANGE.*{NEIGHBOR}"'
TRACE_EOR = 'show bgp trace | include "EOR rx-ed"'
TRACE_SELECTED = ('show bgp trace | include "' + NEIGHBOR.replace(".", "\\.") +
                  '|stale|treewalk|scoped walk|purge|Ignoring GR"')


def adj_events(text, year, since):
    """[(time, 'Up' or 'Down', detail)] of the speaker's session, after `since`."""
    return [(measure.xr_time(m.group(1), year), m.group(2), m.group(3).strip())
            for m in ADJ.finditer(text) if measure.xr_time(m.group(1), year) >= since]


def trace_lines(text, year, since):
    """XR BGP trace lines after `since` that mention the speaker or stale
    paths, as (time, text)."""
    out = []
    for m in TRACE.finditer(text):
        t = measure.xr_time(m.group(1), year)
        line = m.group(3)
        if t >= since and (NEIGHBOR in line or any(k in line for k in TRACE_KEYS)) \
                and "SR-policy" not in line and "NSR" not in line:
            out.append((t, line))
    return out


def eor_times(lines):
    return [t for t, line in lines if "EOR rx-ed" in line and NEIGHBOR in line]


AGE = re.compile(r"^B\s+(\S+) \[[^\]]*\] via [^,]+, (\S+), ", re.M)


def age_seconds(age):
    """XR's route age: hh:mm:ss, or 1d02h, 2w3d and so on, as seconds (a
    lower bound for the coarse forms)."""
    if ":" in age:
        h, m, s = (int(x) for x in age.split(":"))
        return h * 3600 + m * 60 + s
    total, unit = 0, {"w": 604800, "d": 86400, "h": 3600, "m": 60, "s": 1}
    for num, u in re.findall(r"(\d+)([wdhms])", age):
        total += int(num) * unit[u]
    if not total:
        raise Stop(f"unparsed route age {age!r}")
    return total


def census(text, q0, q1, settled, event, want):
    """Prefixes the RIB installed after `settled` (the time the router was
    seen to hold the pre-event set), from `show route ipv4 bgp` read between
    `q0` and `q1`. Nothing is installed between `settled` and `event`. An
    entry is shown with age floor(Q - I), I its install time and Q the
    moment XR listed it, q0 <= Q <= q1:
    - installed at or before `settled`: age >= floor(q0 - settled), the bound;
    - installed at or after `event`: age <= q1 - event.
    So the age tells the two apart only if q1 - event < floor(q0 - settled),
    which (q1 - q0) + 1 < event - settled ensures. A longer read leaves an
    entry installed just after the event able to show an old age: the
    census is then inconclusive, and the run stops rather than call such
    routes kept.

    The RIB's BGP prefixes must also be exactly `want`, each listed once:
    equal counts do not show that, since a prefix missing and another in
    its place keep every count. The run takes its census only from here."""
    if (q1 - q0) + 1 >= event - settled:
        raise Stop(f"census inconclusive: the read took {q1 - q0:.1f} s, not less than "
                   f"{event - settled - 1:.1f} s (the event's distance from the settled "
                   "table, less 1 s), so an install after the event could show an old age")
    bound = int(q0 - settled)
    young, listed = [], []
    for m in AGE.finditer(text):
        listed.append(m.group(1))
        if age_seconds(m.group(2)) < bound:
            young.append(m.group(1))
    seen = set(listed)
    missing, extra = want - seen, seen - want
    if missing or extra or len(listed) != len(seen):
        raise Stop(f"census: the RIB's BGP prefixes are not the desired set: "
                   f"{len(missing)} missing (e.g. {sorted(missing)[:3]}), "
                   f"{len(extra)} unexpected (e.g. {sorted(extra)[:3]}), "
                   f"{len(listed) - len(seen)} listed twice")
    return young, len(listed)


def shortfalls(rows, key, n):
    """Spans in which the router's `key` count held fewer than `n` routes:
    each as the bounds of its start (after the last poll that held n, before
    the first that did not) and of its end. None for an unknown bound."""
    spans, cur, last_full = [], None, None
    for r in rows:
        v = r.get(key)
        if v is None:
            continue
        if v < n:
            if cur is None:
                cur = {"start_after": last_full["t0"] if last_full else None,
                       "start_by": r["t1"], "min": v}
            cur["min"] = min(cur["min"], v)
            cur["last_short_t0"] = r["t0"]
        else:
            if cur is not None:
                cur["end_by"] = r["t1"]
                spans.append(cur)
                cur = None
            last_full = r
    if cur is not None:
        cur["end_by"] = None
        spans.append(cur)
    return spans


def window(span):
    """(lower, upper) bounds on how long a shortfall lasted."""
    lo = span["last_short_t0"] - span["start_by"]
    hi = None if span["end_by"] is None or span["start_after"] is None \
        else span["end_by"] - span["start_after"]
    return max(0.0, lo), hi


PURGED = re.compile(r"prefixes from nbr \S+, purged (\d+), marked gr stale \d+")


def purges(walks, after):
    """Times after `after` at which XR's BGP trace says it purged more of
    the speaker's routes than O holds: only stale routes are purged, W is
    never stale, so such a walk removed routes of T."""
    return [t for t, line in walks if t > after and (m := PURGED.search(line))
            and int(m.group(1)) > len(OBSOLETE)]


def classify(spans_rib, spans_cef, reinstalled, t_down, t_up, purged=()):
    """kept, or flushed-at-stop / flushed-at-up. When XR's trace records the
    purge of routes of T (`purged`), by whether its first came before the
    session was back: the purge is the decision, and the RIB and CEF can
    take longer to empty than the session takes to return. Otherwise by
    when the RIB's (else CEF's) first shortfall began. Routes of T
    installed again with no shortfall seen were removed for less time than
    the polls resolve, so not for the whole outage: removed once the
    session was back (flushed-at-up), or, with no session back,
    'reinstalled'."""
    if purged:
        return "flushed-at-up" if t_up is not None and purged[0] >= t_up \
            else "flushed-at-stop"
    spans = spans_rib or spans_cef
    if not spans:
        if not reinstalled:
            return "kept"
        return "flushed-at-up" if t_up is not None else "reinstalled"
    start = spans[0]["start_by"]
    if t_up is not None and start >= t_up:
        return "flushed-at-up"
    return "flushed-at-stop"


def route_installs(prefixes, year):
    out = {}
    for p in prefixes:
        rib, cef, _ = measure.route_times(p, year)
        out[p] = {"rib": rib, "cef": cef}
    return out


# ── a run ─────────────────────────────────────────────────────────────────


def write(out, name, obj):
    with open(os.path.join(out, name), "w") as f:
        json.dump(obj, f, indent=1)


def settle_router(target, o_want, w_want, timeout, log):
    """Waits until the router holds exactly `target` BGP routes in BGP, the
    RIB and CEF, with `o_want` of O and `w_want` of W, over two polls in a
    row. Returns the end of the first such poll: every route it counted was
    installed by then."""
    end = time.monotonic() + timeout
    ok = 0
    while True:
        p = poll()
        rc = range_counts()
        good = (p["state"] == "Established" and p["bgp"] == p["rib"] == p["cef"] == target
                and rc["o"] == o_want and rc["w"] == w_want)
        ok = ok + 1 if good else 0
        if ok == 1:
            first = p["t1"]
        if ok >= 2:
            return first
        if time.monotonic() > end:
            raise Stop(f"the router did not settle on {target} routes (O {o_want}, W {w_want}) "
                       f"within {timeout} s: last {p} {rc}")
        log(f"  router: {p['state']} bgp {p['bgp']} rib {p['rib']} cef {p['cef']} "
            f"O {rc['o']} W {rc['w']}; want {target}")
        time.sleep(1)


def prepare(sc, n, log, timeout):
    """Brings the speaker to the scenario's configuration and the desired
    set before the event (T + O), and the router to holding exactly that."""
    T = table(n)
    want_cfg = config_text(sc["config"])
    cfg_path = os.path.join(STATE, "speaker", "ironbgpd.toml")
    if running_config() != want_cfg:
        log(f"prepare: restart the speaker with configuration {sc['config']!r}")
        with open(cfg_path, "w") as f:
            f.write(want_cfg)
        old = instance_id()
        if speaker_running():
            stop_speaker("TERM")
        start_speaker()
        iid = wait_instance(old)
        originate(T + OBSOLETE)
        log(f"prepare: CompleteReplay {complete_replay(iid)}")
    else:
        withdraw(NEW)
        have = originated()
        if have > n + len(OBSOLETE):
            raise Stop(f"the speaker originates {have} routes, more than {n} + O: "
                       "use a larger --count or redeploy")
        originate(OBSOLETE + T[max(0, have - len(OBSOLETE)):])
        log(f"prepare: CompleteReplay {complete_replay(instance_id())}")
    have = originated()
    if have != n + len(OBSOLETE):
        raise Stop(f"the speaker originates {have} routes, wanted {n + len(OBSOLETE)}")
    return settle_router(n + len(OBSOLETE), len(OBSOLETE), 0, timeout, log)


def run(args):
    sc = SCENARIOS[args.scenario]
    if args.control and args.scenario not in CONTROL_SCENARIOS:
        raise SystemExit(f"--control runs with --scenario {sorted(CONTROL_SCENARIOS)}")
    out = args.out
    os.makedirs(os.path.join(out, "router"), exist_ok=True)
    logf = open(os.path.join(out, "run.log"), "a")

    def log(msg):
        line = f"{time.strftime('%H:%M:%S')} {msg}"
        print(line, file=sys.stderr)
        logf.write(line + "\n")
        logf.flush()

    n = args.count
    T = table(n)
    year = time.gmtime().tm_year
    deadline = args.timeout
    stopped = None
    res = {"scenario": args.scenario, "control": args.control, "count": n,
           "config": CONFIGS[sc["config"]], "graceful_restart_time": GR_TIME,
           "replay_timeout": REPLAY_TIMEOUT, "predict": sc["predict"], "down_s": args.down}
    try:
        settled = prepare(sc, n, log, deadline)
        res["settled"] = settled
        idx = sampled(n)
        samples = [T[i] for i in idx]
        new_samples = NEW[::25]
        log(f"pre: RIB and CEF times of {len(samples)} sampled routes")
        pre = route_installs(samples, year)
        polls = Poller(poll, os.path.join(out, "polls.jsonl"))
        ranges = Poller(range_counts, os.path.join(out, "ranges.jsonl"), 0.25)
        polls.start()
        ranges.start()
        time.sleep(1)
        replay = T + NEW
        if args.control == "short-replay":
            replay = T[:-1000] + NEW
        if args.control == "keep-obsolete":
            replay = replay + OBSOLETE
        ev = {}
        if sc["event"] in ("TERM", "KILL"):
            old = instance_id()
            ev["signal"], ev["exited"] = stop_speaker(sc["event"])
            log(f"event: SIG{sc['event']}, exited after {ev['exited'] - ev['signal']:.3f} s")
            time.sleep(args.down)
            ev["started"] = start_speaker()
            iid = wait_instance(old)
            ev["api"] = now()
            ev["replay_start"] = now()
            if sc["pace"] == "slow":
                # A controller slower than replay_timeout: the replay goes at
                # an even pace over SLOW_REPLAY s, so the timeout starts the
                # session with about two thirds of it, and the rest arrives
                # over the following SLOW_REPLAY - REPLAY_TIMEOUT s, far
                # longer than the router takes to act on the session's return.
                parts = [replay[i:i + BATCH] for i in range(0, len(replay), BATCH)]
                step = SLOW_REPLAY / len(parts)
                for i, part in enumerate(parts):
                    time.sleep(max(0.0, ev["replay_start"] + i * step - now()))
                    originate(part)
                    if "timeout_released_seen" not in ev and polls.rows \
                            and polls.rows[-1]["t0"] > ev["started"] \
                            and polls.rows[-1]["state"] == "Established":
                        ev["timeout_released_seen"] = now()
                        ev["replayed_at_release"] = (i + 1) * BATCH
                time.sleep(max(0.0, ev["replay_start"] + SLOW_REPLAY - now()))
                if "timeout_released_seen" not in ev:
                    raise Stop("the replay timeout did not start the session before the "
                               "slow replay ended")
            else:
                originate(replay)
            ev["replay_end"] = now()
            if args.control != "no-complete":
                # Sent at `complete`; the daemon sends End-of-RIB before it
                # answers, so the router's receipt may precede the answer.
                ev["complete"] = now()
                ev["complete_outcome"] = complete_replay(iid)
                ev["complete_answered"] = now()
            log(f"controller: replayed {len(replay)} in {ev['replay_end'] - ev['replay_start']:.1f} s, "
                f"CompleteReplay {ev.get('complete_outcome')}")
        else:
            ev["signal"] = now()
            xr_exec(f"clear bgp {NEIGHBOR}" + (" graceful" if sc["event"] == "clear-graceful"
                                                 else ""))
            log(f"event: {sc['event']}")
            withdraw(OBSOLETE)
            originate(NEW)
            ev["changes"] = now()
        res["event"] = ev

        # Every wait from here on ends by this deadline.
        end = time.monotonic() + deadline

        # Controls that act once the session is back.
        if args.control in ("flap", "dip"):
            wait_for(lambda: polls.rows and polls.rows[-1]["t0"] > ev["signal"] + args.down
                     and polls.rows[-1]["state"] == "Established",
                     end, "the session to return before the control", polls, ranges)
            sset = set(samples)
            if args.control == "flap":
                victims = [p for p in T[n // 2 - 3:n // 2 + 3] if p not in sset][:1]
                pause = 2
            else:
                victims = [p for p in T[n // 3:n // 3 + n // 10] if p not in sset]
                pause = 5
            withdraw(victims)
            time.sleep(pause)
            originate(victims)
            log(f"control {args.control}: withdrew and re-originated {len(victims)}")

        # Convergence: exactly T + W, no O, End-of-RIB received after Up.
        target = n + len(NEW)
        stable_since, last_counts, eor_after_up = None, None, None
        while True:
            polls.check()
            ranges.check()
            time.sleep(1)
            p, rc = polls.rows[-1], ranges.rows[-1]
            counts = (p["state"], p["bgp"], p["rib"], p["cef"], rc["o"], rc["w"])
            if counts != last_counts:
                stable_since, last_counts = now(), counts
            adj = adj_events(xr(LOG_ADJ), year, ev["signal"])
            ups = [t for t, kind, _ in adj if kind == "Up"]
            if not any(kind == "Down" for _, kind, _ in adj) and now() - ev["signal"] > 30:
                raise Stop("the router logged no session down within 30 s of the event")
            if ups and eor_after_up is None:
                eors = eor_times(trace_lines(xr(TRACE_EOR), year, ups[-1]))
                eor_after_up = eors[0] if eors else None
            done = (p["state"] == "Established" and p["bgp"] == p["rib"] == p["cef"] == target
                    and rc["o"] == 0 and rc["w"] == len(NEW) and rc["t0"] > p["t0"])
            if done and eor_after_up is not None:
                break
            quiet = now() - stable_since
            if eor_after_up is None and quiet > 60 and p["state"] == "Established" \
                    and ("replay_end" in ev or "changes" in ev):
                raise Stop(f"no End-of-RIB at the router: counts unchanged for {quiet:.0f} s "
                           f"without one after the session came back ({counts})")
            if (eor_after_up is not None and quiet > 30) or time.monotonic() > end:
                what = []
                if rc["o"]:
                    what.append(f"{rc['o']} obsolete routes still held")
                if p["rib"] is not None and p["rib"] - rc["o"] < target:
                    what.append(f"{target - (p['rib'] - rc['o'])} routes missing")
                raise Stop("the router did not converge on the desired set: "
                           f"{'; '.join(what) or 'counts differ'} "
                           f"(state, bgp, rib, cef, O, W = {counts}; want {target}, O 0, W {len(NEW)})")
            log(f"  {p['state']} bgp {p['bgp']} rib {p['rib']} cef {p['cef']} O {rc['o']} "
                f"W {rc['w']} EoR {'yes' if eor_after_up else 'not yet'}")
        res["converged"] = p["t0"]
        log("converged; settling")
        time.sleep(args.settle)
        settled_until = res["converged"] + args.settle
        poll_rows = polls.finish(settled_until)
        range_rows = ranges.finish(settled_until)
        tail = [r for r in poll_rows if r["t0"] >= res["converged"]]
        covered(tail, settled_until)
        if any(r["bgp"] != target or r["rib"] != target or r["cef"] != target for r in tail):
            raise Stop("the router's counts moved after it had converged")

        # The router's own record.
        log("post: sampled times, census, log, trace")
        post = route_installs(samples, year)
        newt = route_installs(new_samples, year)
        q0 = now()
        text = xr("show route ipv4 bgp", timeout=1800)
        q1 = now()
        res["census_read_s"] = q1 - q0
        young, total = census(text, q0, q1, settled, ev["signal"], set(T) | set(NEW))
        logging = xr("show logging")
        trace = xr(TRACE_SELECTED, timeout=600)
        neighbor = xr(f"show bgp neighbor {NEIGHBOR}")
        bgp_config = xr("show running-config router bgp")
        for name, body in (("logging.txt", logging), ("bgp_trace.txt", trace),
                           ("neighbor.txt", neighbor), ("bgp_config.txt", bgp_config)):
            with open(os.path.join(out, "router", name), "w") as f:
                f.write(body)
        r = subprocess.run(["docker", "logs", "--since", str(int(ev["signal"]) - 1), SPEAKER],
                           capture_output=True, text=True)
        with open(os.path.join(out, "speaker.log"), "w") as f:
            f.write(re.sub(r"\x1b\[[0-9;]*m", "", r.stdout + r.stderr))

        adj = adj_events(logging, year, ev["signal"] - 1)
        downs = [t for t, k, _ in adj if k == "Down"]
        ups = [t for t, k, _ in adj if k == "Up"]
        lines = trace_lines(trace, year, ev["signal"] - 1)
        with open(os.path.join(out, "router", "trace_selected.txt"), "w") as f:
            f.writelines(f"{t:.3f} {line}\n" for t, line in lines)
        t_up = ups[-1] if ups else None
        eors = [t for t in eor_times(lines) if t_up is None or t >= t_up]

        tset, wset = set(T), set(NEW)
        young_t = [p for p in young if p in tset]
        young_w = [p for p in young if p in wset]
        # Installed again: a RIB or CEF time after the event. Not "differs
        # from before": CEF's `Updated` can read differently from one
        # query to the next for an entry nothing changed (seen on XRd).
        changed = sorted(p for p in samples if max(post[p]["rib"], post[p]["cef"])
                         > ev["signal"])
        rows = poll_rows
        sp_rib = shortfalls(rows, "rib", n)
        sp_cef = shortfalls(rows, "cef", n)
        purged_t = purges(lines, ev["signal"])
        observed = classify(sp_rib, sp_cef, young_t or changed, downs[0] if downs else None,
                            t_up, purged_t)
        o_gone = next((r for r in range_rows if r["o"] == 0), None)
        o_last = max((r["t0"] for r in range_rows if r["o"] > 0), default=None)

        res.update({
            "router": {"down": downs, "up": ups, "eor_rx": eors,
                       # XR's own record of what it did with the stale paths:
                       # marking them at the drop, and the tree walks that
                       # remove them (F clear, or End-of-RIB).
                       "walks": [(t, line) for t, line in lines
                                 if "treewalk" in line or "marked gr stale" in line
                                 or "purge timer" in line],
                       "fbit_line": next((ln.strip() for ln in neighbor.splitlines()
                                          if "forwarding state" in ln), None),
                       # XR's Graceful Restart timers for this neighbour,
                       # the stale timer (RFC 8538 section 4.1) among them.
                       "gr_lines": [ln.strip() for ln in neighbor.splitlines()
                                    if re.search(r"(?i)stale|restart time|graceful", ln)]},
            "observed": observed,
            "purged_table_at": purged_t,
            "matches_rfc": observed == sc["predict"],
            "shortfalls": {"rib": sp_rib, "cef": sp_cef},
            "windows": {"rib": [window(s) for s in sp_rib], "cef": [window(s) for s in sp_cef]},
            "min": {k: min((r[k] for r in rows if r[k] is not None), default=None)
                    for k in ("rib", "cef")},
            "census": {"routes": total, "young": len(young), "young_table": len(young_t),
                       "young_new": len(young_w), "young_other": len(young) - len(young_t)
                       - len(young_w), "young_table_examples": young_t[:20]},
            "sampled": {"count": len(samples), "reinstalled": len(changed),
                        "rib_after_event": sorted(post[p]["rib"] for p in changed),
                        "cef_after_event": sorted(post[p]["cef"] for p in changed)},
            "new_installed": {"rib": sorted(v["rib"] for v in newt.values()),
                              "cef": sorted(v["cef"] for v in newt.values())},
            "obsolete_removed": {"after": o_last, "by": o_gone["t1"] if o_gone else None},
            "stale_path_s": stale_time(neighbor),
            "fbit_received": fbit_received(next((ln for ln in neighbor.splitlines()
                                                 if "forwarding state" in ln), None)),
        })
        write(out, "samples.json", {"pre": pre, "post": post, "new": newt})

        # Checks.
        if total != target:
            raise Stop(f"census: the RIB lists {total} BGP routes, wanted {target}")
        if len(young_w) != len(NEW):
            raise Stop(f"census: {len(young_w)} of {len(NEW)} new routes installed during the run")
        if not eors:
            raise Stop("no End-of-RIB at the router after the session came back")
        if "complete" in ev and eors[0] < ev["complete"]:
            raise Stop("router times out of order: End-of-RIB received before CompleteReplay "
                       "was called")
        if any(t <= ev["signal"] for v in newt.values() for t in v.values()):
            raise Stop("router times out of order: a new route installed before the event")
        if sc["config"] == "retain-replay" and stale_time(neighbor) is None:
            # Option 2 of #569 rests on the peer's stale timer bounding a
            # route the controller never replays (RFC 8538 section 4.1).
            raise Stop("no finite stale-path time in XR's `show bgp neighbor`")
        if "fbit" in sc and res["fbit_received"] is not sc["fbit"]:
            raise Stop(f"Forwarding State bit at the router: {res['router']['fbit_line']!r}, "
                       f"wanted {'set' if sc['fbit'] else 'clear'}")
        if sc.get("hard"):
            if sp_rib or sp_cef:
                raise Stop(f"table short at the router: RIB min {res['min']['rib']}, "
                           f"CEF min {res['min']['cef']}, wanted at least {n}")
            if young_t or changed:
                raise Stop(f"routes of the table installed again: {len(young_t)} in the census, "
                           f"{len(changed)} of {len(samples)} sampled")
        log(f"observed {observed}; RFC predicts {sc['predict']}")
    except Stop as e:
        stopped = str(e)
        log(f"STOP: {stopped}")
    finally:
        for t in ("polls", "ranges"):
            th = locals().get(t)
            if th is not None:
                th.done.set()
    res["stopped"] = stopped
    if args.control:
        want = CONTROL_REASON[args.control]
        res["control_passed"] = bool(stopped and want in stopped)
        write(out, "result.json", res)
        if res["control_passed"]:
            log(f"control {args.control} PASSED: the run stopped on {want!r}")
            return 0
        log(f"control {args.control} FAILED: wanted a stop on {want!r}, got {stopped!r}")
        return 1
    write(out, "result.json", res)
    return 1 if stopped else 0


def report(args):
    """Verdicts per run. --timings adds durations (keep those private where
    the router's licence requires it)."""
    rows = []
    for d in args.dirs:
        with open(os.path.join(d, "result.json")) as f:
            r = json.load(f)
        if r.get("control"):
            rows.append(f"| control {r['control']} | {r['count']} | "
                        f"{'PASS' if r.get('control_passed') else 'FAIL'} | {r.get('stopped')} |")
            continue
        observed = r.get("observed")
        if not r.get("stopped"):
            # Judged again from what the run kept, so every run is judged by
            # the current classify(): XR's trace as saved, the shortfalls,
            # the census.
            with open(os.path.join(d, "router", "trace_selected.txt")) as f:
                walks = [(float(ln.split(" ", 1)[0]), ln.split(" ", 1)[1]) for ln in f]
            up = r["router"]["up"][-1] if r["router"]["up"] else None
            observed = classify(r["shortfalls"]["rib"], r["shortfalls"]["cef"],
                                r["census"]["young_table"] or r["sampled"]["reinstalled"],
                                None, up, purges(walks, r["event"]["signal"]))
            # The census guard, again from what the run kept (census()).
            if r["census_read_s"] + 1 >= r["event"]["signal"] - r["settled"]:
                r["stopped"] = "census inconclusive: the read was too long"
        line = (f"| {r['scenario']} | {r['count']} | {r['predict']} | {observed} | "
                f"{observed == r['predict']} | "
                f"{'FAIL: ' + r['stopped'] if r.get('stopped') else 'PASS'} | "
                f"table installed again: {'yes' if r.get('census', {}).get('young_table') else 'no'} | "
                f"F received: {fbit_word(r.get('fbit_received'))} |")
        if args.timings and not r.get("stopped"):
            ev, rt = r["event"], r["router"]
            up = rt["up"][-1] if rt["up"] else None
            w = r["windows"]
            line += (f" up +{up - ev['signal']:.2f}s" if up else "") + \
                (f" EoR +{rt['eor_rx'][0] - ev['signal']:.2f}s" if rt["eor_rx"] else "") + \
                f" RIB short {w['rib']} CEF short {w['cef']} min {r['min']}"
        rows.append(line)
    print("\n".join(rows))
    return 0


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(required=True)
    a = sub.add_parser("run")
    a.add_argument("--scenario", required=True, choices=sorted(SCENARIOS))
    a.add_argument("--count", type=int, required=True)
    a.add_argument("--out", required=True)
    a.add_argument("--control", choices=sorted(CONTROL_REASON))
    a.add_argument("--down", type=float, default=3.0, help="seconds the speaker stays down")
    a.add_argument("--settle", type=float, default=10.0,
                   help="seconds the router must hold the desired set after converging")
    a.add_argument("--timeout", type=float, default=1200,
                   help="seconds from the event to wait for the session and convergence")
    a.set_defaults(fn=run)
    r = sub.add_parser("report")
    r.add_argument("dirs", nargs="+")
    r.add_argument("--timings", action="store_true")
    r.set_defaults(fn=report)
    args = ap.parse_args()
    if not shutil.which(GRPCURL) and not os.path.exists(GRPCURL):
        raise SystemExit(f"grpcurl not found ({GRPCURL}); set IRONBGP_GRPCURL")
    sys.exit(args.fn(args))


if __name__ == "__main__":
    main()
