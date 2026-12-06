#!/usr/bin/env python3
"""Replay tests for probe_exporter.py's judgement of a block window.

    python3 -m unittest discover -s lab/observe/hosts -p 'test_*.py'

No network and no lab: each test feeds a Pair the receipts and marks of a
made-up probe stream (a tick every 2 ms, target sent just before its control)
and reads the metric the dashboard reads. The expected values are those of
tools/pathvector-lab/src/probe.rs::block_window, computed by hand for each
stream: the window is the target probes sent in [block RPC, unblock RPC); the
first lost one is the first in send order never received; every probe of the
window delivered after it counts, whenever it was received.
"""

import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import probe_exporter as pe  # noqa: E402

TARGET, CONTROL = "203.0.113.10", "203.0.113.11"
TICK = 0.002


def sent(seq):
    return 1000.0 + seq * TICK


def metric(pair, prefix):
    """Sum of the rendered samples whose name starts with `prefix`."""
    state = pe.State([pair])
    total = 0.0
    for line in state.render().splitlines():
        if line.startswith(prefix) and not line.startswith("#"):
            total += float(line.rsplit(" ", 1)[1])
    return total


def after_block(pair):
    return metric(pair, "pv_lab_probe_delivered_after_block")


class Stream:
    """Delivers probes of a tick 0.1 ms after they were sent, unless told."""

    def __init__(self, history=0):
        self.p = pe.Pair(TARGET, CONTROL, grace=0.05, timeout=10.0)
        self.history = history  # as probe.py send --history

    def tt(self, seq, target):
        """The send history a datagram of tick `seq` carries (None if off)."""
        if not self.history:
            return None
        lo = max(0, seq - self.history + 1)
        return {
            TARGET: [[q, sent(q)] for q in range(lo, seq + 1)],
            CONTROL: [[q, sent(q) + 0.00001] for q in range(lo, seq + (0 if target else 1))],
        }

    def tick(self, seq, target=True, control=True):
        if target:
            self.p.on_recv(TARGET, seq, sent(seq), sent(seq) + 0.0001, self.tt(seq, True))
        if control:
            self.p.on_recv(CONTROL, seq, sent(seq) + 0.00001, sent(seq) + 0.0001,
                           self.tt(seq, False))

    def late_target(self, seq, recv):
        self.p.on_recv(TARGET, seq, sent(seq), recv)

    def evaluate(self, now):
        self.p.evaluate(now)


def blocked_window(s):
    """Seqs 0-4 before the block; block RPC at seq 5's send time; 5 delivered,
    6 lost, 7's target delayed (control arrives); unblock RPC at seq 8's send
    time; 8-10 delivered. The window is seqs 5, 6, 7."""
    for seq in range(5):
        s.tick(seq)
    s.p.mark("block", sent(5))
    s.tick(5)
    s.tick(6, target=False)
    s.tick(7, target=False)
    s.evaluate(sent(7) + 0.2)  # the block shows at seq 6
    s.p.mark("unblock", sent(8))
    for seq in range(8, 11):
        s.tick(seq)
    s.evaluate(sent(10) + 0.2)


class AfterBlock(unittest.TestCase):
    def test_late_delivery_inside_the_window_counts(self):
        # probe.rs: window [5, 6, 7], received {5, 7}, first lost 6,
        # delivered after it: 7. Seq 7 arrives after the unblock was marked.
        s = Stream()
        blocked_window(s)
        self.assertEqual(after_block(s.p), 0)
        s.late_target(7, sent(10) + 0.5)
        s.evaluate(sent(10) + 0.6)
        self.assertEqual(after_block(s.p), 1)

    def test_late_delivery_from_before_the_window_does_not_count(self):
        # Seq 3 was sent before the block RPC: not in the window, so not a
        # delivery after the block, however late it arrives.
        s = Stream()
        for seq in range(5):
            s.tick(seq, target=seq != 3)
        s.p.mark("block", sent(5))
        s.tick(5)
        s.tick(6, target=False)
        s.evaluate(sent(6) + 0.2)
        s.p.mark("unblock", sent(7))
        s.tick(7)
        s.late_target(3, sent(7) + 0.5)
        s.evaluate(sent(7) + 0.6)
        self.assertEqual(after_block(s.p), 0)

    def test_late_first_loss_moves_the_first_loss(self):
        # probe.rs: if 6 and 7 both arrive, nothing in [5, 6, 7] was lost:
        # no first loss, nothing after it.
        s = Stream()
        blocked_window(s)
        s.late_target(7, sent(10) + 0.5)
        s.late_target(6, sent(10) + 0.6)
        s.evaluate(sent(10) + 0.7)
        self.assertEqual(after_block(s.p), 0)
        # The live block latency was taken from seq 6; once the window is
        # fixed, that is counted as revised, and the count stays 0.
        s.p.prune(sent(10) + pe.SETTLE + 1)
        self.assertEqual(metric(s.p, "pv_lab_probe_block_revised_total"), 1)
        self.assertEqual(after_block(s.p), 0)

    def test_delivery_after_the_window_is_evicted_is_counted_unclassified(self):
        s = Stream()
        blocked_window(s)
        s.evaluate(sent(10) + pe.SETTLE + 1)
        s.p.prune(sent(10) + pe.SETTLE + 1)
        s.late_target(7, sent(10) + pe.SETTLE + 2)
        self.assertEqual(after_block(s.p), 0)
        self.assertEqual(metric(s.p, "pv_lab_probe_late_unclassified_total"), 1)

    def test_a_tick_straddling_the_block_rpc_is_not_in_the_window(self):
        # The block RPC falls between seq 5's target send and its control's
        # send: probe.rs places the probe by the target's send time, so seq 5
        # is outside [rpc, until). The window is [6, 7, 8]: 6 delivered, 7 and
        # 8 lost; nothing delivered after the first loss.
        for seeded in (False, True):
            with self.subTest(receipts_before_the_mark=seeded):
                s = Stream()
                for seq in range(5):
                    s.tick(seq)
                rpc = sent(5) + 0.000005  # after the target, before the control
                if seeded:
                    # The receipts are in before the mark: mark() seeds them.
                    s.tick(5)
                    s.tick(6)
                    s.p.mark("block", rpc)
                else:
                    s.p.mark("block", rpc)
                    s.tick(5)
                    s.tick(6)
                s.tick(7, target=False)
                s.tick(8, target=False)
                s.evaluate(sent(8) + 0.2)
                s.p.mark("unblock", sent(9))
                s.tick(9)
                s.evaluate(sent(9) + 0.2)
                self.assertEqual(after_block(s.p), 0)

    def test_on_time_deliveries_after_the_first_loss_count(self):
        # Window [5, 6, 7]: 6 lost, 7 delivered on time, before the unblock.
        s = Stream()
        for seq in range(5):
            s.tick(seq)
        s.p.mark("block", sent(5))
        s.tick(5)
        s.tick(6, target=False)
        s.tick(7)
        s.evaluate(sent(7) + 0.2)
        s.p.mark("unblock", sent(8))
        s.tick(8)
        s.evaluate(sent(8) + 0.2)
        self.assertEqual(after_block(s.p), 1)

    def test_a_tick_lost_whole_at_the_window_edge_is_placed_by_the_history(self):
        # Block RPC at seq 5's send; seq 5's target and control both lost;
        # 6 and 7 leak through; unblock at seq 8's send. probe.rs: window
        # [5, 6, 7], first lost 5, delivered after it 6 and 7: 2. Without
        # the send history the sink never learns that seq 5 was sent inside
        # the window, sees [6, 7] with nothing lost, and reports 0: it hides
        # the leak. With it, tick 6's datagrams carry seq 5's send time.
        for history, expected in ((4, 2), (0, 0)):
            with self.subTest(history=history):
                s = Stream(history)
                for seq in range(5):
                    s.tick(seq)
                s.p.mark("block", sent(5))
                s.tick(5, target=False, control=False)
                s.tick(6)
                s.tick(7)
                s.evaluate(sent(7) + 0.2)
                s.p.mark("unblock", sent(8))
                s.tick(8)
                s.evaluate(sent(8) + 0.2)
                self.assertEqual(after_block(s.p), expected)


class ControlLoss(unittest.TestCase):
    def test_a_reordered_control_is_not_lost(self):
        # Controls 0, 2, 1, each delivered once: nothing was lost.
        s = Stream()
        for seq in (0, 2, 1):
            s.tick(seq, target=False)
        s.evaluate(sent(2) + 11.0)  # past --timeout
        self.assertEqual(metric(s.p, "pv_lab_probe_control_lost_total"), 0)

    def test_a_control_missing_past_the_timeout_is_lost(self):
        s = Stream()
        for seq in (0, 2):
            s.tick(seq, target=False)
        s.evaluate(sent(2) + 1.0)
        self.assertEqual(metric(s.p, "pv_lab_probe_control_lost_total"), 0)
        s.evaluate(sent(2) + 11.0)
        self.assertEqual(metric(s.p, "pv_lab_probe_control_lost_total"), 1)
        s.tick(1, target=False)  # too late: still counted
        self.assertEqual(metric(s.p, "pv_lab_probe_control_lost_total"), 1)


if __name__ == "__main__":
    unittest.main()
