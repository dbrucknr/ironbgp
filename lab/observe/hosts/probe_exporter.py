#!/usr/bin/env python3
"""Block and unblock latency from the probe stream, as Prometheus metrics.

    probe_exporter.py --probe /lab/probe.py --metrics-port 9102 \\
        --pair 203.0.113.10=203.0.113.11 [--pair TARGET=CONTROL ...]

Runs `probe.py sink` as a child and reads its JSON lines (lab/common/hosts/
probe.py, unchanged). The sender sends one datagram per destination per tick,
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
    def __init__(self, target, control, grace, timeout):
        self.target, self.control = target, control
        self.grace, self.timeout = grace, timeout
        self.ctrl = {}  # seq -> (t_sent, t_recv)
        self.tgt = {}   # seq -> (t_sent, t_recv)
        self.max_ctrl = -1
        self.block = None    # pending: {"t", "next", "until"}
        self.unblock = None  # pending: {"t"}
        self.first_lost = None  # seq that showed the current block, until its unblock
        self.hist = {"block": Histogram(), "unblock": Histogram()}
        self.last = {"block": float("nan"), "unblock": float("nan")}
        self.marks = {"block": 0, "unblock": 0}
        self.unresolved = {"block": 0, "unblock": 0}
        self.received = {"target": 0, "control": 0}
        self.control_gaps = 0
        self.after_block = 0
        self.results = []

    def resolve(self, op, t, latency):
        self.hist[op].observe(latency)
        self.last[op] = latency
        self.results.append({"dst": self.target, "op": op, "t": t, "latency": latency})
        del self.results[:-10000]

    def count_after_block(self, first_lost, until):
        """Target probes delivered after the block showed and sent before the
        unblock was requested. Counted once both ends are known, so that a
        probe sent after the unblock but received before its mark is not."""
        self.after_block += sum(1 for s, (ts, _) in self.tgt.items()
                                if s > first_lost and ts < until)

    def on_recv(self, dst, seq, t_sent, t):
        if dst == self.control:
            self.received["control"] += 1
            if self.max_ctrl >= 0 and seq > self.max_ctrl + 1:
                self.control_gaps += seq - self.max_ctrl - 1
            self.max_ctrl = max(self.max_ctrl, seq)
            self.ctrl[seq] = (t_sent, t)
        else:
            self.received["target"] += 1
            self.tgt.setdefault(seq, (t_sent, t))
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
            self.block = {"t": t, "next": min(later) if later else self.max_ctrl + 1}
            self.first_lost = None
        else:
            if self.block is not None:
                self.block["until"] = t
            elif self.first_lost is not None:
                self.count_after_block(self.first_lost, t)
            self.first_lost = None
            if self.unblock is not None:
                self.unresolved["unblock"] += 1
            self.unblock = None
            hits = [(tr, s) for s, (ts, tr) in self.tgt.items() if ts >= t]
            if hits:
                self.resolve("unblock", t, min(hits)[0] - t)
            else:
                self.unblock = {"t": t}

    def evaluate(self, now):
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
                        if "until" in b:  # the unblock was marked already
                            self.count_after_block(b["next"], b["until"])
                        else:
                            self.first_lost = b["next"]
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
        for d in (self.ctrl, self.tgt):
            old = [s for s, (_, tr) in d.items() if now - tr > KEEP]
            for s in old:
                del d[s]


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
        h("# HELP pv_lab_probe_control_lost_total Control probes missing from the sequence (must stay 0).")
        h("# TYPE pv_lab_probe_control_lost_total counter")
        for p in self.pairs:
            h(f'pv_lab_probe_control_lost_total{{dst="{p.control}"}} {p.control_gaps}')
        h("# HELP pv_lab_probe_delivered_after_block_total Target probes delivered after a block had taken effect.")
        h("# TYPE pv_lab_probe_delivered_after_block_total counter")
        for p in self.pairs:
            h(f'pv_lab_probe_delivered_after_block_total{{dst="{p.target}"}} {p.after_block}')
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
    args = ap.parse_args()
    pairs = []
    for spec in args.pair:
        target, control = spec.split("=", 1)
        pairs.append(Pair(target, control, args.grace, args.timeout))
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
                    p.on_recv(r["dst"], r["seq"], r["t_sent"], r["t"])
    stop.set()
    sys.exit(child.wait())


if __name__ == "__main__":
    main()
