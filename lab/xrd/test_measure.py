#!/usr/bin/env python3
"""Unit tests of measure.py's milestone logic, on synthetic polls; no lab.

    python3 lab/xrd/test_measure.py

Run by `cargo test -p pathvector-lab --test xrd_measure`. PV_XRD_MEASURE
names another measure.py to test (a mutant, for the negative control).

The router's counts include the urgent routes as well as the table: `bulk`'s
received count its own, the RIB's and CEF's both speakers'. A layer must be
judged complete only when it holds the whole table, so urgent routes must
never stand in for missing table routes.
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


def fresh():
    return {"established": None, "bgp": None, "rib": None, "cef": None}


class Milestones(unittest.TestCase):
    def test_urgent_routes_do_not_complete_a_short_table(self):
        # Table of 100; the router holds 99 of its routes and 2 urgent routes
        # from each session. Counting all routes, every layer reaches 100.
        first = fresh()
        c = poll(10.0, 10.5, bulk_rcvd=99 + 2, urgent_rcvd=2, rib=99 + 4, cef=99 + 4)
        measure.advance(first, 9.0, c, 100, {"bulk": 2, "urgent": 2})
        self.assertEqual(first["established"], (9.0, 10.5))
        self.assertIsNone(first["bgp"])
        self.assertIsNone(first["rib"])
        self.assertIsNone(first["cef"])

    def test_a_layer_completes_with_the_whole_table(self):
        first = fresh()
        started = {"bulk": 2, "urgent": 2}
        # BGP has the table, the RIB and CEF do not yet.
        measure.advance(first, 9.0, poll(10.0, 10.5, 102, 2, 99 + 4, 50 + 4), 100, started)
        self.assertEqual(first["bgp"], (9.0, 10.5))
        self.assertIsNone(first["rib"])
        # The next poll sees the RIB complete: bounded from this poll's start.
        measure.advance(first, 10.0, poll(11.0, 11.5, 102, 2, 104, 80 + 4), 100, started)
        self.assertEqual(first["bgp"], (9.0, 10.5))
        self.assertEqual(first["rib"], (10.0, 11.5))
        self.assertIsNone(first["cef"])
        measure.advance(first, 11.0, poll(12.0, 12.5, 102, 2, 104, 104), 100, started)
        self.assertEqual(first["cef"], (11.0, 12.5))

    def test_an_urgent_route_in_flight_makes_completion_late_not_early(self):
        # The third urgent route on `bulk` has been started but not received:
        # the table of 100 is complete, yet it is not judged so until that
        # route arrives. Conservative: late, never early.
        first = fresh()
        c = poll(10.0, 10.5, bulk_rcvd=100 + 2, urgent_rcvd=2, rib=104, cef=104)
        measure.advance(first, 9.0, c, 100, {"bulk": 3, "urgent": 2})
        self.assertIsNone(first["bgp"])
        self.assertIsNone(first["rib"])

    def test_a_session_not_up_completes_nothing(self):
        first = fresh()
        c = poll(10.0, 10.5, None, 2, 2, 2, state="Active")
        measure.advance(first, 9.0, c, 100, {"bulk": 2, "urgent": 2})
        self.assertEqual(first, fresh())


if __name__ == "__main__":
    unittest.main(verbosity=2)
