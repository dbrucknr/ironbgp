#!/usr/bin/env python3
"""Random probe streams through probe_exporter.py, for a differential test.

    differential.py [--exporter PATH] [--seed N] [--replays N]

Prints one JSON line per replay: the target probes as the sender logged them
(seq, send time) and as the sink received them, the block windows (block RPC,
unblock RPC), and what the exporter judged after the whole stream had been fed
to it. tools/pathvector-lab/tests/exporter_differential.rs runs this and
judges the same probes with probe.rs::block_window, the oracle, and fails on
any difference.

Each replay is seeded (seed, replay number), so a failure reproduces. The
streams mix what has broken the exporter's accounting before: ticks whose
target and control straddle an RPC, receipts long after the unblock mark,
reordering, random loss of targets and controls, leaks through a block, and
marks that arrive late.

What the sink cannot know. Each datagram carries the send times of the last
--history ticks (default 4, as the lab's sender; probe.py send --history), so
a target probe that never arrives still has a send time at the sink once a
later datagram of the pair arrives. A replay where every datagram that carried
a lost target's send time was lost too is marked "invisible": the exporter
then places that tick by its control's send time (microseconds later) or by
the known probes on either side, and can judge differently from a sender's
log. The test reports those apart. --history 0 replays without the history,
as probe.py sends by default (and as exporters before it took one). The comparison is made at settle time: after every
receipt is in, before any window is evicted (eviction is covered by
test_probe_exporter.py).

--exporter loads another copy of the exporter, for checking that the test
catches the bugs of earlier versions.
"""

import argparse
import importlib.util
import json
import os
import random

TARGET, CONTROL = "203.0.113.10", "203.0.113.11"
TICK = 0.002
DELTA = 0.00001  # a control leaves this long after its target
T0 = 1000.0


def load(path):
    spec = importlib.util.spec_from_file_location("probe_exporter_under_test", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def rpc_near(rng, t_k, stats, straddle):
    r = rng.random()
    if r < straddle:
        stats["straddle"] += 1
        return t_k + DELTA / 2  # after the target, before the control
    if r < straddle + 0.1:
        stats["on_send"] += 1
        return t_k  # exactly at the target's send
    return t_k + rng.uniform(0, TICK)


def history(sent, q, k, target):
    """The "tt" a datagram of tick q carries (probe.py send --history k): the
    send times of the last k ticks, the control's up to the previous tick when
    the datagram is the target (sent first in its tick)."""
    if k <= 0:
        return None
    lo = max(0, q - k + 1)
    return {
        TARGET: [[s, sent[s]] for s in range(lo, q + 1)],
        CONTROL: [[s, sent[s] + DELTA] for s in range(lo, q + (0 if target else 1))],
    }


def replay(rng, stats, hist):
    n = rng.randint(40, 200)
    sent = [T0 + k * TICK + rng.uniform(0, TICK / 4) for k in range(n)]
    windows = []
    k = rng.randint(1, 20)
    while k < n - 5 and len(windows) < 3:
        rpc = rpc_near(rng, sent[k], stats, 0.25)
        k2 = k + rng.randint(1, 30)
        if k2 >= n - 2:
            break
        # An unblock that straddles a tick usually strands a lost target
        # outside the sink's view (see above): rarer, so most replays judge.
        until = rpc_near(rng, sent[k2], stats, 0.08)
        windows.append((rpc, until))
        k = k2 + rng.randint(2, 30)

    def blocked(t):
        return any(rpc + e1 <= t < until + e2 for (rpc, until), (e1, e2) in zip(windows, effects))

    effects = [(rng.uniform(0, 0.006), rng.uniform(0, 0.006)) for _ in windows]

    def delay():
        if rng.random() < 0.04:
            stats["late"] += 1
            return rng.uniform(0.05, 0.5)
        return rng.uniform(0.0001, 0.0004)

    target_recv, control_recv = {}, {}
    for q, t in enumerate(sent):
        if blocked(t):
            if rng.random() < 0.05:
                stats["leak"] += 1
                target_recv[q] = t + delay()
        elif rng.random() < 0.97:
            target_recv[q] = t + delay()
        if rng.random() < 0.97:
            control_recv[q] = t + DELTA + delay()
        else:
            stats["control_lost"] += 1

    events = []  # (time, order, kind, payload)
    for q, tr in target_recv.items():
        events.append((tr, 0, "recv", (TARGET, q, sent[q], tr, history(sent, q, hist, True))))
    for q, tr in control_recv.items():
        events.append((tr, 0, "recv", (CONTROL, q, sent[q] + DELTA, tr, history(sent, q, hist, False))))
    last_mark = 0.0
    for rpc, until in windows:
        for op, t in (("block", rpc), ("unblock", until)):
            m = t + rng.uniform(0.003, 0.02)
            if rng.random() < 0.1:
                stats["late_mark"] += 1
                m += rng.uniform(0.05, 0.4)
            m = max(m, last_mark + 1e-6)
            last_mark = m
            events.append((m, 1, "mark", (op, t)))
    events.sort(key=lambda e: (e[0], e[1]))

    return sent, target_recv, control_recv, windows, events


def invisible(sent, target_recv, control_recv, windows, k):
    """Whether a tick's place in a window is beyond what the sink can know.
    A target's send time is known if it arrived or if any datagram that
    carried it in its history (the next k - 1 ticks) arrived."""
    exact = set(target_recv)
    if k > 0:
        exact |= {q for s in target_recv for q in range(max(0, s - k + 1), s + 1)}
        exact |= {q for s in control_recv for q in range(max(0, s - k + 1), s + 1)}
    known = sorted(exact | set(control_recv))
    seen_at = {q: sent[q] if q in exact else sent[q] + DELTA for q in known}
    for rpc, until in windows:
        inside = [q for q in known if rpc <= seen_at[q] < until]
        lo, hi = (min(inside), max(inside)) if inside else (None, None)
        for q, t in enumerate(sent):
            if q in exact:
                continue
            truth = rpc <= t < until
            if q in control_recv:
                if truth != (rpc <= t + DELTA < until):
                    return True
            elif truth and not (lo is not None and lo < q < hi):
                return True
    return False


def judge(pe, events):
    p = pe.Pair(TARGET, CONTROL, 0.05, 10.0)
    now = T0
    for t, _, kind, payload in events:
        now = t
        if kind == "recv":
            if payload[4] is None:
                p.on_recv(*payload[:4])  # what an exporter without history takes
            else:
                p.on_recv(*payload)
        else:
            p.mark(*payload)
        p.evaluate(now)
    p.evaluate(now + 11.0)  # past every timeout; no prune, so nothing is evicted
    total = 0.0
    for line in pe.State([p]).render().splitlines():
        if line.startswith("pv_lab_probe_delivered_after_block"):
            total += float(line.rsplit(" ", 1)[1])
    windows = None
    if hasattr(p, "windows") and all(hasattr(w, "judgement") for w in p.windows):
        windows = [list(w.judgement()) for w in p.windows]
    return int(total), windows


def main():
    here = os.path.dirname(os.path.abspath(__file__))
    ap = argparse.ArgumentParser()
    ap.add_argument("--exporter", default=os.path.join(here, "probe_exporter.py"))
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--replays", type=int, default=3000)
    ap.add_argument("--history", type=int, default=4,
                    help="ticks of send history per datagram, as probe.py send --history (0: none)")
    args = ap.parse_args()
    pe = load(args.exporter)
    k = args.history
    for i in range(args.replays):
        stats = dict.fromkeys(
            ("straddle", "on_send", "late", "leak", "control_lost", "late_mark"), 0)
        rng = random.Random(args.seed * 1_000_003 + i)
        sent, target_recv, control_recv, windows, events = replay(rng, stats, k)
        after, judged = judge(pe, events)
        print(json.dumps({
            "replay": i,
            "sent": sent,
            "received": {str(q): t for q, t in target_recv.items()},
            "windows": windows,
            "exporter_after": after,
            "exporter_windows": judged,
            "invisible": invisible(sent, target_recv, control_recv, windows, k),
            "stats": stats,
        }, separators=(",", ":")))


if __name__ == "__main__":
    main()
