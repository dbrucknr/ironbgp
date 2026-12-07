#!/usr/bin/env python3
"""Unit tests of measure.py's milestone logic, on synthetic polls; no lab.

    python3 lab/xrd/test_measure.py

Run by `cargo test -p pathvector-lab --test xrd_measure`. PV_XRD_MEASURE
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
_path = os.environ.get("PV_XRD_MEASURE", os.path.join(HERE, "measure.py"))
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
        first = fresh()
        c = poll(10.0, 10.5, bulk_rcvd=99 + 2, urgent_rcvd=2, rib=99 + 4, cef=99 + 4)
        self.assertEqual(measure.layers_at_size(first, c, 100), ["bgp", "rib", "cef"])
        measure.advance(first, 9.0, c, 100, held(bgp=2, rib=4))
        self.assertEqual(first["established"], (9.0, 10.5))
        self.assertIsNone(first["bgp"])
        self.assertIsNone(first["rib"])
        self.assertIsNone(first["cef"])

    def test_a_layer_completes_with_the_whole_table(self):
        first = fresh()
        # BGP has the table, the RIB and CEF do not yet.
        measure.advance(first, 9.0, poll(10.0, 10.5, 102, 2, 99 + 4, 50 + 4), 100,
                        held(bgp=2, rib=4))
        self.assertEqual(first["bgp"], (9.0, 10.5))
        self.assertIsNone(first["rib"])
        # The next poll sees the RIB complete: bounded from this poll's start.
        measure.advance(first, 10.0, poll(11.0, 11.5, 102, 2, 104, 80 + 4), 100,
                        held(bgp=2, rib=4))
        self.assertEqual(first["bgp"], (9.0, 10.5))
        self.assertEqual(first["rib"], (10.0, 11.5))
        self.assertIsNone(first["cef"])
        self.assertEqual(measure.layers_at_size(first, poll(12.0, 12.5, 102, 2, 104, 104), 100),
                         ["cef"])
        measure.advance(first, 11.0, poll(12.0, 12.5, 102, 2, 104, 104), 100,
                        held(bgp=2, rib=4))
        self.assertEqual(first["cef"], (11.0, 12.5))

    def test_a_poll_short_of_the_size_needs_no_urgent_count(self):
        first = fresh()
        c = poll(10.0, 10.5, 60, 2, 50, 30)
        self.assertEqual(measure.layers_at_size(first, c, 100), [])
        measure.advance(first, 9.0, c, 100, measure.NO_URGENT)
        self.assertEqual(first["established"], (9.0, 10.5))
        self.assertIsNone(first["bgp"])

    def test_a_session_not_up_completes_nothing(self):
        first = fresh()
        c = poll(10.0, 10.5, None, 2, 2, 2, state="Active")
        measure.advance(first, 9.0, c, 100, measure.NO_URGENT)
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
        first = fresh()
        p1 = poll(10.0, 10.5, 100 + 3, 3, 100 + 5, 100 + 5)
        p2 = poll(11.0, 11.5, 100 + 3, 3, 100 + 6, 100 + 6)
        (c, urgent), calls = self.run_bracket(
            [held(2, 4), held(3, 6), held(3, 6), held(3, 6)], [p1, p2])
        self.assertEqual(calls, ["urgent", "poll", "urgent"] * 2)
        self.assertIs(c, p2)
        self.assertEqual(urgent, held(3, 6))
        measure.advance(first, 9.0, c, 100, urgent)
        self.assertEqual(first["bgp"], (9.0, 11.5))
        self.assertEqual(first["rib"], (9.0, 11.5))
        self.assertEqual(first["cef"], (9.0, 11.5))

    def test_urgent_routes_that_never_settle_stop_the_run(self):
        p = poll(10.0, 10.5, 103, 3, 105, 105)
        with self.assertRaises(measure.Stop):
            self.run_bracket([held(i, 2 * i) for i in range(10)], [p] * 5, give_up_after=3)


if __name__ == "__main__":
    unittest.main(verbosity=2)
