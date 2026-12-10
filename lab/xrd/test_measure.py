#!/usr/bin/env python3
"""Unit tests of measure.py's milestone logic, on synthetic polls; no lab.

    python3 lab/xrd/test_measure.py

Run by `cargo test -p ironbgp-lab --test xrd_measure`. IRONBGP_XRD_MEASURE
names another measure.py to test (a mutant, for the negative control).

The router's counts include the urgent routes as well as the table: `bulk`'s
received count its own, the RIB's and CEF's both speakers'. A layer must be
judged complete only when it holds the whole table, so urgent routes must
never stand in for missing table routes; and urgent routes still arriving
must not keep a complete table from being judged so.
"""

import importlib.util
import os
import sys
import unittest

sys.dont_write_bytecode = True
HERE = os.path.dirname(os.path.abspath(__file__))
_path = os.environ.get("IRONBGP_XRD_MEASURE", os.path.join(HERE, "measure.py"))
_spec = importlib.util.spec_from_file_location("measure", _path)
measure = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(measure)

BULK, URGENT = measure.NEIGHBORS["bulk"], measure.NEIGHBORS["urgent"]


def poll(t0, t1, bulk_rcvd, urgent_rcvd, rib, cef, state="Established"):
    return {"t0": t0, "t1": t1,
            "sessions": {BULK: (state, bulk_rcvd), URGENT: ("Established", urgent_rcvd)},
            "rib_bgp": rib, "cef_bgp": cef}


def held(bgp, rib):
    """Urgent routes as `urgent_present` reports them: `bulk`'s in BGP, both
    speakers' in the RIB, and the RIB's for CEF."""
    return {"bgp": bgp, "rib": rib, "cef": rib}


def fresh():
    return {"established": None, "bgp": None, "rib": None, "cef": None}


class Milestones(unittest.TestCase):
    def test_urgent_routes_do_not_complete_a_short_table(self):
        # Table of 100; the router holds 99 of its routes and 2 urgent routes
        # from each session. Counting all routes, every layer reaches 100.
        first, lower = fresh(), dict.fromkeys(fresh(), 9.0)
        c = poll(10.0, 10.5, bulk_rcvd=99 + 2, urgent_rcvd=2, rib=99 + 4, cef=99 + 4)
        self.assertEqual(measure.layers_at_size(first, c, 100), ["bgp", "rib", "cef"])
        measure.advance(first, lower, c, 100, held(bgp=2, rib=4))
        self.assertEqual(first["established"], (9.0, 10.5))
        self.assertIsNone(first["bgp"])
        self.assertIsNone(first["rib"])
        self.assertIsNone(first["cef"])

    def test_a_layer_completes_with_the_whole_table(self):
        first, lower = fresh(), dict.fromkeys(fresh(), 9.0)
        # BGP has the table, the RIB and CEF do not yet.
        measure.advance(first, lower, poll(10.0, 10.5, 102, 2, 99 + 4, 50 + 4), 100,
                        held(bgp=2, rib=4))
        self.assertEqual(first["bgp"], (9.0, 10.5))
        self.assertIsNone(first["rib"])
        # The next poll sees the RIB complete: bounded from this poll's start.
        measure.advance(first, lower, poll(11.0, 11.5, 102, 2, 104, 80 + 4), 100,
                        held(bgp=2, rib=4))
        self.assertEqual(first["bgp"], (9.0, 10.5))
        self.assertEqual(first["rib"], (10.0, 11.5))
        self.assertIsNone(first["cef"])
        self.assertEqual(measure.layers_at_size(first, poll(12.0, 12.5, 102, 2, 104, 104), 100),
                         ["cef"])
        measure.advance(first, lower, poll(12.0, 12.5, 102, 2, 104, 104), 100,
                        held(bgp=2, rib=4))
        self.assertEqual(first["cef"], (11.0, 12.5))

    def test_a_cef_poll_rejected_on_the_ribs_count_is_no_lower_bound(self):
        # Table of 100 in CEF by 9.5. A poll from 10.0 sees CEF at 100 while
        # the RIB holds 2 urgent routes CEF has not yet: CEF is complete, but
        # with the RIB's urgent count standing in it is not judged so. It
        # does not prove CEF incomplete, so the bound still starts before 9.5.
        first, lower = fresh(), dict.fromkeys(fresh(), 9.0)
        rib_done = poll(10.0, 10.5, 100 + 1, 1, 100 + 2, 100)
        measure.advance(first, lower, rib_done, 100, held(bgp=1, rib=2))
        self.assertEqual(first["rib"], (9.0, 10.5))
        self.assertIsNone(first["cef"])
        self.assertEqual(lower["cef"], 9.0)
        measure.advance(first, lower, poll(11.0, 11.5, 101, 1, 102, 102), 100,
                        held(bgp=1, rib=2))
        self.assertEqual(first["cef"], (9.0, 11.5))

    def test_a_poll_short_of_the_size_proves_every_layer_incomplete(self):
        first, lower = fresh(), dict.fromkeys(fresh(), 9.0)
        measure.advance(first, lower, poll(10.0, 10.5, 60, 2, 50, 30), 100, measure.NO_URGENT)
        self.assertEqual(lower, {"established": 9.0, "bgp": 10.0, "rib": 10.0, "cef": 10.0})

    def test_a_poll_short_of_the_size_needs_no_urgent_count(self):
        first, lower = fresh(), dict.fromkeys(fresh(), 9.0)
        c = poll(10.0, 10.5, 60, 2, 50, 30)
        self.assertEqual(measure.layers_at_size(first, c, 100), [])
        measure.advance(first, lower, c, 100, measure.NO_URGENT)
        self.assertEqual(first["established"], (9.0, 10.5))
        self.assertIsNone(first["bgp"])

    def test_a_session_not_up_completes_nothing(self):
        first, lower = fresh(), dict.fromkeys(fresh(), 9.0)
        c = poll(10.0, 10.5, None, 2, 2, 2, state="Active")
        measure.advance(first, lower, c, 100, measure.NO_URGENT)
        self.assertEqual(first, fresh())


class Bracket(unittest.TestCase):
    """A poll is judged with the urgent routes read before and after it, only
    when both reads agree: an urgent route arriving during the poll must
    neither complete a short table nor make a complete one look short."""

    def run_bracket(self, reads, polls, give_up_after=None):
        reads, polls, calls = list(reads), list(polls), []

        def urgent():
            calls.append("urgent")
            return reads.pop(0)

        def counts():
            calls.append("poll")
            return polls.pop(0)

        tries = iter(range(10 ** 6))
        give_up = (lambda: False) if give_up_after is None \
            else (lambda: next(tries) + 1 >= give_up_after)
        return measure.bracketed(counts, urgent, give_up), calls

    def test_an_urgent_route_arriving_during_the_poll_is_not_judged_on(self):
        # Table of 100, complete. During the first poll a third urgent route
        # from each session arrives: before 2/4, after 3/6. That poll is not
        # used; the next, with no arrival, is.
        first, lower = fresh(), dict.fromkeys(fresh(), 9.0)
        p1 = poll(10.0, 10.5, 100 + 3, 3, 100 + 5, 100 + 5)
        p2 = poll(11.0, 11.5, 100 + 3, 3, 100 + 6, 100 + 6)
        (c, urgent), calls = self.run_bracket(
            [held(2, 4), held(3, 6), held(3, 6), held(3, 6)], [p1, p2])
        self.assertEqual(calls, ["urgent", "poll", "urgent"] * 2)
        self.assertIs(c, p2)
        self.assertEqual(urgent, held(3, 6))
        measure.advance(first, lower, c, 100, urgent)
        self.assertEqual(first["bgp"], (9.0, 11.5))
        self.assertEqual(first["rib"], (9.0, 11.5))
        self.assertEqual(first["cef"], (9.0, 11.5))

    def test_urgent_routes_that_never_settle_stop_the_run(self):
        p = poll(10.0, 10.5, 103, 3, 105, 105)
        with self.assertRaises(measure.Stop):
            self.run_bracket([held(i, 2 * i) for i in range(10)], [p] * 5, give_up_after=3)


class IdleWait(unittest.TestCase):
    """An idle run is judged once the router holds, on every layer, what it
    held before the blocks plus every block sent: not once the layers merely
    agree, which they do on the previous route set too, or when empty."""

    SENT = [{"session": "bulk"}, {"session": "urgent"}, {"session": "bulk"}]

    def test_layers_agreeing_on_the_previous_routes_is_not_caught_up(self):
        base = poll(1.0, 1.5, 0, 0, 0, 0)
        # The last bulk block's RPC has returned; its route has not arrived.
        c = poll(5.0, 5.5, 1, 1, 2, 2)
        self.assertTrue(measure.layers_agree(c))
        self.assertFalse(measure.idle_caught_up(c, base, self.SENT))

    def test_an_empty_router_is_not_caught_up(self):
        base = poll(1.0, 1.5, 0, 0, 0, 0)
        self.assertFalse(measure.idle_caught_up(poll(5.0, 5.5, 0, 0, 0, 0), base, self.SENT))

    def test_every_block_on_every_layer_is_caught_up(self):
        # A table of 1000 on bulk before the blocks.
        base = poll(1.0, 1.5, 1000, 0, 1000, 1000)
        self.assertFalse(measure.idle_caught_up(poll(5.0, 5.5, 1002, 1, 1003, 1002),
                                                base, self.SENT))
        self.assertTrue(measure.idle_caught_up(poll(6.0, 6.5, 1002, 1, 1003, 1003),
                                               base, self.SENT))


class Controls(unittest.TestCase):
    """A negative control's run must reach the check it breaks and stop on
    it; stopping elsewhere (a convergence wait timing out) proves nothing."""

    SENT = IdleWait.SENT

    def test_no_community_waits_for_no_block_so_it_reaches_the_route_oracle(self):
        # The router's policy drops every block: it holds what it held.
        base = poll(1.0, 1.5, 1000, 0, 1000, 1000)
        accepted = measure.idle_accepted(self.SENT, "no-community")
        self.assertTrue(measure.idle_caught_up(poll(5.0, 5.5, 1000, 0, 1000, 1000),
                                               base, accepted))

    def test_other_runs_wait_for_every_block(self):
        for control in (None, "late-clock"):
            self.assertEqual(measure.idle_accepted(self.SENT, control), self.SENT)

    def test_a_control_passes_only_on_its_own_check(self):
        for control, reason in measure.CONTROL_REASON.items():
            ok, _ = measure.control_verdict(control, f"198.19.0.1/32: {reason} ...")
            self.assertEqual(ok, 0, control)
        wrong = [("no-community", "router holds every block: not within 300 s; last {}"),
                 ("no-community", "198.19.0.1/32: not in the router's RIB via Null0"),
                 ("late-clock", "198.19.0.1/32: not a best BGP route with 64496:666"),
                 ("late-clock", None)]
        for control, stopped in wrong:
            status, message = measure.control_verdict(control, stopped)
            self.assertEqual(status, 1, (control, stopped))
            self.assertIn("FAILED", message)


if __name__ == "__main__":
    unittest.main(verbosity=2)
