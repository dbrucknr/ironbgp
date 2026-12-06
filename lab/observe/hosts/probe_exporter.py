#!/usr/bin/env python3
"""Block and unblock latency from the probe stream, as Prometheus metrics.

    probe_exporter.py --probe /lab/probe.py --metrics-port 9102 \\
        --pair 203.0.113.10=203.0.113.11 [--pair TARGET=CONTROL ...]

Runs `probe.py sink` as a child and reads its JSON lines (lab/common/hosts/
probe.py). The sender sends one datagram per destination per tick,
all with the tick's sequence number, so a control probe that arrived says
that the target probe of the same tick was sent at about the same time
(microseconds apart): a target sequence number missing while its control
arrived is a lost target probe.

A driver (burst.py) marks each block and unblock it requests:

    POST /mark  {"dst": "203.0.113.10", "op": "block" | "unblock", "t": <epoch s>}

`t` is when the RPC was requested, from the host clock that every container
shares. The latencies are those of pathvector-lab's probe judgement
(tools/pathvector-lab/src/probe.rs):

  block    send time of the first lost target probe sent at or after the
           block's `t`, minus `t`: an upper bound on when the block took
           effect. A probe counts as lost once its control has been in for
           --grace seconds without it.
  unblock  receive time of the first target probe sent at or after the
           unblock's `t`, minus `t`.

The resolution is one tick of the sender (2 ms at its default 500/s).

Each block is also judged as block_window in probe.rs judges it, once its
unblock is marked: the window is the target probes sent in [block t, unblock t)
(by send sequence, as the sender numbered them); the first lost is the first
of them in send order that was never received; every probe of the window
received after it is a delivery after the block, *whenever* it is received.
So a closed window keeps taking late receipts for --settle seconds after its
unblock (and at most MAX_WINDOWS windows are kept), and only then is its
count fixed:

  pv_lab_probe_delivered_after_block    gauge: the sum over every judged
           window, as probe.rs would report it now. It can go down: a late
           receipt of the first lost probe moves the first loss later.
  pv_lab_probe_block_revised_total      windows whose final first loss is not
           the one the live block latency was measured from.
  pv_lab_probe_late_unclassified_total  target receipts that belong to a window
           no longer kept, so could not be judged (counted, not dropped).

A probe is placed by its target's send time (as probe.rs places it): its own
when the target arrived, else the one a later datagram carried in its send
history (`probe.py send --history K`: every datagram carries the send times of
the last K ticks), else its control's; a tick the sink never heard of is in a
window when known members of the window lie on both sides. With the history
on, the exporter matches probe.rs unless every datagram of the pair for K
ticks after a lost target is lost too. Without it (probe.py's default), a lost
target whose RPC fell between it and its control, or a tick with both lost at
a window's edge, can be placed wrongly, and the count can be lower than
probe.rs's as well as higher (README.md).

Tests: python3 -m unittest discover -s lab/observe/hosts -p 'test_*.py', and
the differential test against probe.rs in
tools/pathvector-lab/tests/exporter_differential.rs (cargo test).

GET /metrics serves the histograms and counters; GET /cycles?since=<epoch s>
returns the resolved cycles as JSON, for burst.py's own summary. Lab only:
no authentication.
"""

import argparse
import json
import signal
import socket
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse


class Server(ThreadingHTTPServer):
    """IPv6 and IPv4 on one socket."""

    address_family = socket.AF_INET6

    def server_bind(self):
        self.socket.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
        super().server_bind()

BUCKETS = (0.001, 0.002, 0.003, 0.005, 0.0075, 0.01, 0.015, 0.02, 0.03, 0.05,
           0.075, 0.1, 0.15, 0.2, 0.3, 0.5, 0.75, 1.0, 2.0, 5.0, 10.0)
KEEP = 120.0  # seconds of probe receipts kept for retroactive judgement
SETTLE = 30.0  # seconds a closed window still takes late receipts
MAX_WINDOWS = 1000  # closed windows kept at most; the oldest is fixed first
EVICTED_KEEP = 10000  # boundaries of fixed windows kept, to classify late receipts


class Window:
    """One block's probes, judged as probe.rs::block_window judges them."""

    # A target received with a send time this long before the block RPC is
    # remembered as outside the window, in case its control (sent microseconds
    # later) falls inside. Older ones cannot straddle the RPC.
    STRADDLE = 1.0

    def __init__(self, rpc):
        self.rpc = rpc
        self.until = None   # the unblock's t, once marked
        # seq -> send time of every probe known to be in the window: the
        # target's own send time when it was received (probe.rs places a
        # probe by it), else its control's, microseconds later.
        self.sent = {}
        self.target_known = set()  # seqs whose target send time is known
        self.recv = set()   # target seqs of the window received, whenever
        self.before = set()  # seqs whose target was sent before the RPC
        self.live_first = None  # the seq the live block latency came from

    def holds(self, t_sent):
        return t_sent >= self.rpc and (self.until is None or t_sent < self.until)

    def note(self, seq, t_sent, kind):
        """Files what the sink learned of one tick; True if it belongs to this
        window. kind: "target" (the target probe arrived), "sent" (a later
        datagram's history gave the target's send time) or "control"."""
        if kind != "control":
            if not self.holds(t_sent):
                # The target's send time decides: a control in the window
                # does not bring its tick in (the RPC fell between them).
                self.sent.pop(seq, None)
                if self.rpc - self.STRADDLE <= t_sent < self.rpc:
                    self.before.add(seq)
                return False
            self.sent[seq] = t_sent
            self.target_known.add(seq)
            if kind == "target":
                self.recv.add(seq)
            return True
        if seq in self.before:
            return True  # its target, sent before the RPC, decided already
        if not self.holds(t_sent):
            return False
        if seq not in self.target_known:
            self.sent[seq] = t_sent
        return True

    def close(self, until):
        self.until = until
        for seq in [q for q, ts in self.sent.items() if ts >= until]:
            del self.sent[seq]
            self.target_known.discard(seq)
            self.recv.discard(seq)

    def members(self):
        """The window's seqs in send order. A seq between two known members
        that the sink never heard of (target and control both lost) was sent
        between them, so it is in the window too, and lost."""
        return range(min(self.sent), max(self.sent) + 1) if self.sent else range(0)

    def first_lost(self):
        return next((q for q in self.members() if q not in self.recv), None)

    def delivered_after(self):
        f = self.first_lost()
        return 0 if f is None else sum(1 for q in self.recv if q > f)

    def judgement(self):
        """(sent, delivered, delivered after the first loss), as block_window."""
        m = self.members()
        return len(m), len(self.recv), self.delivered_after()


class Histogram:
    def __init__(self):
        self.counts = [0] * len(BUCKETS)
        self.count = 0
        self.sum = 0.0

    def observe(self, v):
        self.count += 1
        self.sum += v
        for i, b in enumerate(BUCKETS):
            if v <= b:
                self.counts[i] += 1

    def render(self, name, labels, out):
        for b, c in zip(BUCKETS, self.counts):
            out.append(f'{name}_bucket{{{labels},le="{b}"}} {c}')
        out.append(f'{name}_bucket{{{labels},le="+Inf"}} {self.count}')
        out.append(f"{name}_sum{{{labels}}} {self.sum:.6f}")
        out.append(f"{name}_count{{{labels}}} {self.count}")


class Pair:
    def __init__(self, target, control, grace, timeout, settle=SETTLE):
        self.target, self.control = target, control
        self.grace, self.timeout, self.settle = grace, timeout, settle
        self.ctrl = {}  # seq -> (t_sent, t_recv)
        self.tgt = {}   # seq -> (t_sent, t_recv)
        self.tsent = {}  # seq -> target send time, from a datagram's history
        self.max_ctrl = -1
        self.block = None    # pending: {"t", "next", "until"}
        self.unblock = None  # pending: {"t"}
        self.open = None      # the Window of the block in progress
        self.windows = []     # closed Windows still taking late receipts
        self.fixed_after = 0  # deliveries after a block in windows no longer kept
        self.evicted = []     # (rpc, until) of windows no longer kept, oldest first
        self.evicted_dropped = False
        self.revised = 0
        self.late_unclassified = 0
        self.hist = {"block": Histogram(), "unblock": Histogram()}
        self.last = {"block": float("nan"), "unblock": float("nan")}
        self.marks = {"block": 0, "unblock": 0}
        self.unresolved = {"block": 0, "unblock": 0}
        self.received = {"target": 0, "control": 0}
        self.control_gaps = 0  # controls missing for --timeout: lost
        self.ctrl_missing = {}  # seq -> when its gap was seen
        self.results = []

    def resolve(self, op, t, latency):
        self.hist[op].observe(latency)
        self.last[op] = latency
        self.results.append({"dst": self.target, "op": op, "t": t, "latency": latency})
        del self.results[:-10000]

    def delivered_after_block(self):
        return self.fixed_after + sum(w.delivered_after() for w in self.windows)

    def classify(self, seq, t_sent, kind):
        """Files a receipt (or a learned target send time) in the window it
        was sent in, if any."""
        if self.open is not None and self.open.note(seq, t_sent, kind):
            return
        if self.windows and t_sent >= self.windows[-1].until:
            return  # sent after every closed window: the usual case
        for w in self.windows:
            if w.note(seq, t_sent, kind):
                return
        if kind == "target" and self.evicted and t_sent < self.evicted[-1][1]:
            oldest = self.evicted[0][0]
            if (self.evicted_dropped and t_sent < oldest) or any(
                    rpc <= t_sent < until for rpc, until in self.evicted):
                self.late_unclassified += 1

    def fix(self, w):
        """Stops taking late receipts for `w`: its count is final."""
        self.fixed_after += w.delivered_after()
        if w.live_first is not None and w.first_lost() != w.live_first:
            self.revised += 1
        self.evicted.append((w.rpc, w.until))
        if len(self.evicted) > EVICTED_KEEP:
            del self.evicted[0]
            self.evicted_dropped = True

    def on_recv(self, dst, seq, t_sent, t, tt=None):
        """One receipt. `tt` is the datagram's send history (probe.py send
        --history): target send times the sink may have no other way to know."""
        for q, ts in (tt or {}).get(self.target, ()):
            if q not in self.tgt and q not in self.tsent:
                self.tsent[q] = ts
                self.classify(q, ts, "sent")
        if dst == self.control:
            self.received["control"] += 1
            if self.max_ctrl >= 0 and seq > self.max_ctrl + 1:
                # Missing for now: reordered, or lost if still missing after
                # --timeout (evaluate).
                for q in range(self.max_ctrl + 1, seq):
                    self.ctrl_missing[q] = t
            self.ctrl_missing.pop(seq, None)
            self.max_ctrl = max(self.max_ctrl, seq)
            self.ctrl[seq] = (t_sent, t)
            self.classify(seq, t_sent, "control")
        else:
            self.received["target"] += 1
            if seq not in self.tgt:
                self.tgt[seq] = (t_sent, t)
                self.classify(seq, t_sent, "target")
            u = self.unblock
            if u is not None and t_sent >= u["t"]:
                self.resolve("unblock", u["t"], t - u["t"])
                self.unblock = None

    def mark(self, op, t):
        self.marks[op] += 1
        if op == "block":
            if self.block is not None:
                self.unresolved["block"] += 1
            if self.unblock is not None:
                self.unresolved["unblock"] += 1
                self.unblock = None
            later = [s for s, (ts, _) in self.ctrl.items() if ts >= t]
            # A block with no unblock is not judged (probe.rs has no window
            # for it either): its window is replaced by this one.
            w = self.open = Window(t)
            self.block = {"t": t, "next": min(later) if later else self.max_ctrl + 1, "w": w}
            for q, (ts, _) in self.ctrl.items():
                w.note(q, ts, "control")
            for q, ts in self.tsent.items():
                if q not in self.tgt:
                    w.note(q, ts, "sent")
            for q, (ts, _) in self.tgt.items():
                w.note(q, ts, "target")
        else:
            if self.block is not None:
                self.block["until"] = t
            if self.open is not None:
                self.open.close(t)
                self.windows.append(self.open)
                self.open = None
                while len(self.windows) > MAX_WINDOWS:
                    self.fix(self.windows.pop(0))
            if self.unblock is not None:
                self.unresolved["unblock"] += 1
            self.unblock = None
            hits = [(tr, s) for s, (ts, tr) in self.tgt.items() if ts >= t]
            if hits:
                self.resolve("unblock", t, min(hits)[0] - t)
            else:
                self.unblock = {"t": t}

    def evaluate(self, now):
        for q in [q for q, seen in self.ctrl_missing.items() if now - seen > self.timeout]:
            del self.ctrl_missing[q]
            self.control_gaps += 1
        b = self.block
        if b is not None:
            closed = False
            # Up to the newest control in: a control older than that and
            # absent was lost, and is skipped.
            while b["next"] < self.max_ctrl:
                c = self.ctrl.get(b["next"])
                if c is not None:
                    if now - c[1] < self.grace:
                        break
                    if "until" in b and c[0] >= b["until"]:
                        closed = True  # every target probe of the window arrived
                        break
                    if b["next"] not in self.tgt:
                        self.resolve("block", b["t"], c[0] - b["t"])
                        b["w"].live_first = b["next"]
                        self.block = b = None
                        break
                b["next"] += 1
            if b is not None and (closed or now - b["t"] > self.timeout):
                self.unresolved["block"] += 1
                self.block = None
        u = self.unblock
        if u is not None and now - u["t"] > self.timeout:
            self.unresolved["unblock"] += 1
            self.unblock = None

    def prune(self, now):
        while self.windows and now - self.windows[0].until > self.settle:
            self.fix(self.windows.pop(0))
        for d in (self.ctrl, self.tgt):
            old = [s for s, (_, tr) in d.items() if now - tr > KEEP]
            for s in old:
                del d[s]
        for s in [s for s, ts in self.tsent.items() if now - ts > KEEP]:
            del self.tsent[s]


class State:
    def __init__(self, pairs):
        self.lock = threading.Lock()
        self.pairs = pairs
        self.by_dst = {}
        for p in pairs:
            self.by_dst[p.target] = p
            self.by_dst[p.control] = p
        self.unexpected = 0
        self.sink_up = 0

    def render(self):
        out = []
        h = out.append
        h("# HELP pv_lab_probe_block_seconds First lost target probe's send time minus the block RPC time.")
        h("# TYPE pv_lab_probe_block_seconds histogram")
        for p in self.pairs:
            p.hist["block"].render("pv_lab_probe_block_seconds", f'dst="{p.target}"', out)
        h("# HELP pv_lab_probe_unblock_seconds First delivered target probe's receive time minus the unblock RPC time.")
        h("# TYPE pv_lab_probe_unblock_seconds histogram")
        for p in self.pairs:
            p.hist["unblock"].render("pv_lab_probe_unblock_seconds", f'dst="{p.target}"', out)
        h("# HELP pv_lab_probe_last_seconds The latest resolved latency of each kind.")
        h("# TYPE pv_lab_probe_last_seconds gauge")
        for p in self.pairs:
            for op, v in p.last.items():
                h(f'pv_lab_probe_last_seconds{{dst="{p.target}",op="{op}"}} {v}')
        h("# HELP pv_lab_probe_marks_total Blocks and unblocks marked by the driver.")
        h("# TYPE pv_lab_probe_marks_total counter")
        for p in self.pairs:
            for op, v in p.marks.items():
                h(f'pv_lab_probe_marks_total{{dst="{p.target}",op="{op}"}} {v}')
        h("# HELP pv_lab_probe_unresolved_total Marks whose effect the probes never showed (timeout, or superseded).")
        h("# TYPE pv_lab_probe_unresolved_total counter")
        for p in self.pairs:
            for op, v in p.unresolved.items():
                h(f'pv_lab_probe_unresolved_total{{dst="{p.target}",op="{op}"}} {v}')
        h("# HELP pv_lab_probe_received_total Probes the sink received.")
        h("# TYPE pv_lab_probe_received_total counter")
        for p in self.pairs:
            h(f'pv_lab_probe_received_total{{dst="{p.target}",role="target"}} {p.received["target"]}')
            h(f'pv_lab_probe_received_total{{dst="{p.control}",role="control"}} {p.received["control"]}')
        h("# HELP pv_lab_probe_control_lost_total Control probes missing from the sequence for --timeout seconds (must stay 0).")
        h("# TYPE pv_lab_probe_control_lost_total counter")
        for p in self.pairs:
            h(f'pv_lab_probe_control_lost_total{{dst="{p.control}"}} {p.control_gaps}')
        h("# HELP pv_lab_probe_delivered_after_block Target probes of a block window delivered after its first lost one (probe.rs block_window), over every judged window. Must stay 0.")
        h("# TYPE pv_lab_probe_delivered_after_block gauge")
        for p in self.pairs:
            h(f'pv_lab_probe_delivered_after_block{{dst="{p.target}"}} {p.delivered_after_block()}')
        h("# HELP pv_lab_probe_block_revised_total Windows whose final first loss differs from the one the live block latency used.")
        h("# TYPE pv_lab_probe_block_revised_total counter")
        for p in self.pairs:
            h(f'pv_lab_probe_block_revised_total{{dst="{p.target}"}} {p.revised}')
        h("# HELP pv_lab_probe_late_unclassified_total Target receipts for a window no longer kept: not judged.")
        h("# TYPE pv_lab_probe_late_unclassified_total counter")
        for p in self.pairs:
            h(f'pv_lab_probe_late_unclassified_total{{dst="{p.target}"}} {p.late_unclassified}')
        h("# TYPE pv_lab_probe_unexpected_total counter")
        h(f"pv_lab_probe_unexpected_total {self.unexpected}")
        h("# TYPE pv_lab_probe_sink_up gauge")
        h(f"pv_lab_probe_sink_up {self.sink_up}")
        return "\n".join(out) + "\n"


def serve(state, port):
    class Handler(BaseHTTPRequestHandler):
        def reply(self, code, body, ctype):
            data = body.encode()
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            url = urlparse(self.path)
            with state.lock:
                if url.path == "/metrics":
                    return self.reply(200, state.render(), "text/plain; version=0.0.4")
                if url.path == "/cycles":
                    since = float(parse_qs(url.query).get("since", ["0"])[0])
                    rows = [r for p in state.pairs for r in p.results if r["t"] >= since]
                    rows.sort(key=lambda r: r["t"])
                    return self.reply(200, json.dumps(rows), "application/json")
            self.reply(404, "not found\n", "text/plain")

        def do_POST(self):
            if urlparse(self.path).path != "/mark":
                return self.reply(404, "not found\n", "text/plain")
            try:
                n = int(self.headers.get("Content-Length", "0"))
                m = json.loads(self.rfile.read(n))
                op, t, dst = m["op"], float(m["t"]), m["dst"]
                if op not in ("block", "unblock"):
                    raise ValueError(op)
            except (ValueError, KeyError, TypeError) as e:
                return self.reply(400, f"bad mark: {e}\n", "text/plain")
            with state.lock:
                p = state.by_dst.get(dst)
                if p is None or p.target != dst:
                    return self.reply(400, f"{dst} is not a target\n", "text/plain")
                p.mark(op, t)
            self.reply(200, '{"ok":true}\n', "application/json")

        def log_message(self, *_):
            pass

    httpd = Server(("::", port), Handler)
    httpd.daemon_threads = True
    threading.Thread(target=httpd.serve_forever, daemon=True).start()


def ticker(state, stop):
    last_prune = 0.0
    while not stop.wait(0.005):
        now = time.time()
        with state.lock:
            for p in state.pairs:
                p.evaluate(now)
            if now - last_prune > 5:
                for p in state.pairs:
                    p.prune(now)
                last_prune = now


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--probe", default="/lab/probe.py")
    ap.add_argument("--port", type=int, default=9000)
    ap.add_argument("--tcp-port", type=int, default=9001)
    ap.add_argument("--metrics-port", type=int, default=9102)
    ap.add_argument("--pair", action="append", required=True, help="TARGET=CONTROL")
    ap.add_argument("--grace", type=float, default=0.05)
    ap.add_argument("--timeout", type=float, default=10.0)
    ap.add_argument("--settle", type=float, default=SETTLE,
                    help="seconds a closed block window still takes late receipts")
    args = ap.parse_args()
    pairs = []
    for spec in args.pair:
        target, control = spec.split("=", 1)
        pairs.append(Pair(target, control, args.grace, args.timeout, args.settle))
    state = State(pairs)
    serve(state, args.metrics_port)
    stop = threading.Event()
    threading.Thread(target=ticker, args=(state, stop), daemon=True).start()

    child = subprocess.Popen(
        [sys.executable, args.probe, "sink", "--port", str(args.port),
         "--tcp-port", str(args.tcp_port)],
        stdout=subprocess.PIPE, text=True, bufsize=1)

    def forward(signum, _frame):
        child.send_signal(signum)

    signal.signal(signal.SIGTERM, forward)
    signal.signal(signal.SIGINT, forward)
    for line in child.stdout:
        try:
            r = json.loads(line)
        except ValueError:
            continue
        ev = r.get("event")
        with state.lock:
            if ev == "start":
                state.sink_up = 1
            elif ev == "stop":
                state.sink_up = 0
            elif ev == "recv_garbage":
                state.unexpected += 1
            elif ev == "recv":
                p = state.by_dst.get(r["dst"])
                if p is None:
                    state.unexpected += 1
                else:
                    p.on_recv(r["dst"], r["seq"], r["t_sent"], r["t"], r.get("tt"))
    stop.set()
    sys.exit(child.wait())


if __name__ == "__main__":
    main()
