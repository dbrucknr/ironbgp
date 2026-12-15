#!/usr/bin/env python3
"""Unit tests of restart.py's verdict logic, on synthetic router answers; no
lab.

    python3 lab/xrd-restart/test_restart.py

Run by `cargo test -p ironbgp-lab --test xrd_restart`. IRONBGP_XRD_RESTART names
another restart.py to test (a mutant, for the negative control).

The expected results come from the definitions in restart.py's docstring
and README.md, worked by hand for each case, not from running the code.
"""

import importlib.util
import os
import sys
import unittest

sys.dont_write_bytecode = True
HERE = os.path.dirname(os.path.abspath(__file__))
_path = os.environ.get("IRONBGP_XRD_RESTART", os.path.join(HERE, "restart.py"))
_spec = importlib.util.spec_from_file_location("restart", _path)
restart = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(restart)


def p(t, rib, cef=None, state="Established"):
    """A count poll that ran from t to t + 0.2."""
    return {"t0": t, "t1": t + 0.2, "state": state, "bgp": rib, "rib": rib,
            "cef": rib if cef is None else cef}


class Shortfalls(unittest.TestCase):
    def test_never_short(self):
        rows = [p(0, 100), p(1, 105), p(2, 100)]
        self.assertEqual(restart.shortfalls(rows, "rib", 100), [])

    def test_one_dip_is_bounded_by_the_polls_around_it(self):
        rows = [p(0, 100), p(1, 100), p(2, 40), p(3, 0), p(4, 60), p(5, 100), p(6, 100)]
        [s] = restart.shortfalls(rows, "rib", 100)
        # Started after the last full poll began (1) and by the end of the
        # first short one (2.2); ended by the end of the first full one (5.2).
        self.assertEqual((s["start_after"], s["start_by"], s["end_by"], s["min"]),
                         (1, 2.2, 5.2, 0))
        lo, hi = restart.window(s)
        # At least from the end of the first short poll to the start of the
        # last (4 - 2.2), at most from 1 to 5.2.
        self.assertAlmostEqual(lo, 1.8)
        self.assertAlmostEqual(hi, 4.2)

    def test_a_poll_without_a_count_is_skipped_not_full(self):
        # Down: the summary shows a state, not a count; the RIB still counts.
        rows = [p(0, 100), {"t0": 1, "t1": 1.2, "state": "Idle", "bgp": None, "rib": None,
                            "cef": None}, p(2, 50), p(3, 100)]
        [s] = restart.shortfalls(rows, "rib", 100)
        self.assertEqual(s["start_after"], 0)

    def test_an_open_shortfall_has_no_end(self):
        [s] = restart.shortfalls([p(0, 100), p(1, 10)], "rib", 100)
        self.assertIsNone(s["end_by"])
        self.assertIsNone(restart.window(s)[1])

    def test_short_from_the_first_poll_has_no_start_bound(self):
        [s] = restart.shortfalls([p(0, 10), p(1, 100)], "rib", 100)
        self.assertIsNone(s["start_after"])
        self.assertIsNone(restart.window(s)[1])

    def test_two_dips_are_two_spans(self):
        rows = [p(0, 100), p(1, 99), p(2, 100), p(3, 98), p(4, 100)]
        self.assertEqual(len(restart.shortfalls(rows, "rib", 100)), 2)

    def test_cef_is_judged_on_its_own_count(self):
        rows = [p(0, 100, 100), p(1, 100, 90), p(2, 100, 100)]
        self.assertEqual(restart.shortfalls(rows, "rib", 100), [])
        self.assertEqual(len(restart.shortfalls(rows, "cef", 100)), 1)


class Classify(unittest.TestCase):
    def span(self, start_by):
        return [{"start_after": start_by - 1, "start_by": start_by, "end_by": start_by + 5,
                 "min": 0, "last_short_t0": start_by + 4}]

    def test_kept(self):
        self.assertEqual(restart.classify([], [], [], 10, 20), "kept")

    def test_reinstalled_without_a_count_dip_is_a_flush_once_up(self):
        # Removed for less than a poll: not for the outage, so after Up.
        self.assertEqual(restart.classify([], [], ["100.64.0.1/32"], 10, 20), "flushed-at-up")
        self.assertEqual(restart.classify([], [], ["100.64.0.1/32"], 10, None), "reinstalled")

    def test_short_after_up_is_a_flush_at_up(self):
        self.assertEqual(restart.classify(self.span(21), [], [], 10, 20), "flushed-at-up")

    def test_short_before_up_is_a_flush_at_the_stop(self):
        self.assertEqual(restart.classify(self.span(12), [], [], 10, 20), "flushed-at-stop")

    def test_xr_purge_decides_when(self):
        # XR purged the table before Up, though the RIB emptied after it.
        self.assertEqual(restart.classify(self.span(21), [], [], 10, 20, [15]),
                         "flushed-at-stop")
        self.assertEqual(restart.classify([], [], ["100.64.0.1/32"], 10, 20, [22]),
                         "flushed-at-up")

    def test_purges_count_only_walks_that_removed_the_table(self):
        line = "[NBR]:3657: prefixes from nbr 198.51.100.2, purged {}, marked gr stale {}, afi: IPv4"
        walks = [(5, line.format(0, 100254)),             # the drop: marked, none purged
                 (9, line.format(len(restart.OBSOLETE), 0)),   # End-of-RIB: O only
                 (12, line.format(len(restart.OBSOLETE) + 1, 0)),
                 (3, line.format(100254, 0))]             # before the event
        self.assertEqual(restart.purges(walks, 4), [12])

    def test_cef_alone_short_counts(self):
        self.assertEqual(restart.classify([], self.span(21), [], 10, 20), "flushed-at-up")


class Census(unittest.TestCase):
    def test_ages(self):
        self.assertEqual(restart.age_seconds("00:01:05"), 65)
        self.assertEqual(restart.age_seconds("1d02h"), 93600)
        self.assertEqual(restart.age_seconds("2w3d"), 2 * 604800 + 3 * 86400)
        with self.assertRaises(restart.Stop):
            restart.age_seconds("never")

    def test_young_means_installed_after_settled(self):
        text = "\n".join([
            "B    100.64.0.1/32 [20/0] via 0.0.0.0, 00:02:00, Null0",   # old
            "B    100.64.0.2/32 [20/0] via 0.0.0.0, 00:00:59, Null0",   # 59 < 60: young
            "B    100.64.0.3/32 [20/0] via 0.0.0.0, 00:01:00, Null0",   # 60: not proven
            "B    100.120.1.1/32 [20/0] via 0.0.0.0, 00:00:05, Null0",  # young
            "C    198.51.100.0/24 is directly connected, 00:10:00, MgmtEth0/RP0/CPU0/0",
        ])
        # Read from q0 = 1060.5 with the router settled at 1000: an entry
        # installed by then shows at least floor(60.5) = 60 s.
        # The event at 1050, the read ending at 1062.
        want = {"100.64.0.1/32", "100.64.0.2/32", "100.64.0.3/32", "100.120.1.1/32"}
        young, total = restart.census(text, 1060.5, 1062, 1000, 1050, want)
        self.assertEqual(total, 4)
        self.assertEqual(young, ["100.64.0.2/32", "100.120.1.1/32"])

    def test_same_count_substitution_is_caught(self):
        # 100.64.0.2/32 missing and 100.121.0.1/32 in its place: every count
        # still matches, the prefixes do not.
        text = "\n".join([
            "B    100.64.0.1/32 [20/0] via 0.0.0.0, 00:02:00, Null0",
            "B    100.121.0.1/32 [20/0] via 0.0.0.0, 00:02:00, Null0",
        ])
        want = {"100.64.0.1/32", "100.64.0.2/32"}
        with self.assertRaisesRegex(restart.Stop, "1 missing.*1 unexpected"):
            restart.census(text, 1060.5, 1062, 1000, 1050, want)
        # A prefix listed twice in place of another: the same.
        twice = text.replace("100.121.0.1/32", "100.64.0.1/32")
        with self.assertRaisesRegex(restart.Stop, "not the desired set"):
            restart.census(twice, 1060.5, 1062, 1000, 1050, want)
        # Each defect alone: one unexpected prefix, one listed twice.
        both = text + "\nB    100.64.0.2/32 [20/0] via 0.0.0.0, 00:02:00, Null0"
        with self.assertRaisesRegex(restart.Stop, "0 missing.*1 unexpected"):
            restart.census(both, 1060.5, 1062, 1000, 1050, want)
        dup = twice + "\nB    100.64.0.2/32 [20/0] via 0.0.0.0, 00:02:00, Null0"
        with self.assertRaisesRegex(restart.Stop, "0 missing.*0 unexpected.*1 listed twice"):
            restart.census(dup, 1060.5, 1062, 1000, 1050, want)

    def test_long_read_is_inconclusive(self):
        # Settled at 1000, read from 1100: a route reinstalled at 1005 and
        # listed at 1120 shows age 115 >= floor(1100 - 1000), so it would
        # pass for kept. The read (40 s) is not shorter than the event's
        # distance from the settled table less 1 s (4 s): stop.
        text = "B    100.64.0.1/32 [20/0] via 0.0.0.0, 00:01:55, Null0"
        with self.assertRaisesRegex(restart.Stop, "inconclusive"):
            restart.census(text, 1100, 1140, 1000, 1005, {"100.64.0.1/32"})
        # The boundary: a read of exactly event - settled - 1 is refused too.
        with self.assertRaisesRegex(restart.Stop, "inconclusive"):
            restart.census(text, 1100, 1104, 1000, 1005, {"100.64.0.1/32"})
        restart.census(text, 1100, 1103.9, 1000, 1005, {"100.64.0.1/32"})


class Observers(unittest.TestCase):
    """A poller that fails, or stops early, must fail the run."""

    # run() takes the pollers' rows only from Poller.finish(), so these drive
    # the path run() uses; a run cannot reach its verdicts around it.

    def poller(self, fail_after=None):
        calls = []

        def fn():
            calls.append(1)
            if fail_after is not None and len(calls) > fail_after:
                raise RuntimeError("poll died")
            t = restart.now()
            return {"t0": t, "t1": t}
        p = restart.Poller(fn, os.devnull, 0.01)
        p.start()
        return p

    def test_finish_returns_rows_that_reach_the_end(self):
        p = self.poller()
        until = restart.now()
        while not p.rows or p.rows[-1]["t1"] < until:
            p.done.wait(0.01)
        self.assertTrue(p.finish(until))

    def test_finish_reports_a_poller_that_failed_while_settling(self):
        p = self.poller(fail_after=3)
        p.join(5)     # it has failed and exited on its own
        with self.assertRaisesRegex(restart.Stop, "poll died"):
            p.finish(restart.now())

    def test_finish_reports_polls_that_stopped_short(self):
        p = self.poller()
        while not p.rows:  # rows exist, but none reaches the end
            p.done.wait(0.01)
        with self.assertRaisesRegex(restart.Stop, "settling interval"):
            p.finish(restart.now() + 0.5)

    def test_wait_ends_at_the_deadline(self):
        # The session never returns: the control's wait must end, not hang.
        with self.assertRaisesRegex(restart.Stop, "timed out waiting for the session"):
            restart.wait_for(lambda: False, restart.time.monotonic() + 0.05,
                             "the session", step=0.01)
        restart.wait_for(lambda: True, restart.time.monotonic() - 1, "x")

    def test_wait_reports_a_failed_observer(self):
        p = self.poller(fail_after=0)
        p.join(5)
        with self.assertRaisesRegex(restart.Stop, "poll died"):
            restart.wait_for(lambda: False, restart.time.monotonic() + 5, "x", p, step=0.01)
        p.done.set()

    def test_polls_must_cover_the_settling_interval(self):
        rows = [{"t0": 100, "t1": 101}, {"t0": 101, "t1": 105}]
        restart.covered(rows, 105)
        with self.assertRaisesRegex(restart.Stop, "settling interval"):
            restart.covered(rows, 110)
        with self.assertRaisesRegex(restart.Stop, "settling interval"):
            restart.covered([], 110)


class Exec(unittest.TestCase):
    """xr_cli exits 0 when XR rejects a command; a rejected `clear` must stop
    the run, not pass for a reset."""

    def run_with(self, answer):
        saved = restart.xr
        restart.xr = lambda cmd: answer
        try:
            return restart.xr_exec("clear bgp 198.51.100.2 graceful")
        finally:
            restart.xr = saved

    def test_rejected(self):
        for answer in ("showtech_helper error: Parsing of command failed\n"
                       "                    ^\n% Invalid input detected at '^' marker.\n",
                       "clear bgp ipv4 unicast 198.51.100.2\n\n% Incomplete command.\n"):
            with self.assertRaises(restart.Stop):
                self.run_with(answer)

    def test_accepted(self):
        self.run_with("----- clear bgp 198.51.100.2 graceful -----\n")


class RouterText(unittest.TestCase):
    LOG = (
        "RP/0/RP0/CPU0:Dec  8 15:28:38.221 UTC: bgp[1084]: %ROUTING-BGP-5-ADJCHANGE_DETAIL : "
        "neighbor 198.51.100.2 Up (VRF: default; AFI/SAFI: 1/1) (AS: 64496) \n"
        "RP/0/RP0/CPU0:Dec  8 15:29:12.610 UTC: bgp[1084]: %ROUTING-BGP-5-ADJCHANGE_DETAIL : "
        "neighbor 198.51.100.2 Down - Peer closing down the session (VRF: default; AFI/SAFI: "
        "1/1) (AS: 64496) \n"
        "RP/0/RP0/CPU0:Dec  8 15:29:17.691 UTC: bgp[1084]: %ROUTING-BGP-5-ADJCHANGE_DETAIL : "
        "neighbor 198.51.100.3 Up (VRF: default; AFI/SAFI: 1/1) (AS: 64496) \n")
    TRACE = (
        "Dec  8 15:29:14.611 default-bgp/spkr-tr2-nbr 0/RP0/CPU0 t5914 [NBR]:3657: prefixes "
        "from nbr 198.51.100.2, purged 0, marked gr stale 10, afi: IPv4 Unicast\n"
        "Dec  8 15:29:17.692 default-bgp/spkr-tr2-nbr 0/RP0/CPU0 t5909 [NBR]:1314: "
        "TBL:default (1/1), EOR rx-ed from vrf 0x60000000 nbr '198.51.100.2', afi:0, "
        "accepted prefix count:10, explicit:1\n"
        "Dec  8 15:29:18.000 default-bgp/spkr-tr2-nbr 0/RP0/CPU0 t5909 [NBR]:1314: "
        "TBL:default (1/1), EOR rx-ed from vrf 0x60000000 nbr '198.51.100.3', afi:0, "
        "accepted prefix count:10, explicit:1\n"
        "Dec  8 15:29:19.000 default-bgp/spkr-tr2-sr 0/RP0/CPU0 t5913 [SR]:1614: SR-policy "
        "table walk, afi 23, OP - sweep-stale done\n")

    def test_adj_events_only_this_neighbor_and_after(self):
        t = restart.measure.xr_time
        ev = restart.adj_events(self.LOG, 2026, t("Dec 8 15:29:00.000", 2026))
        self.assertEqual([(k, round(x - t("Dec 8 15:29:12.610", 2026), 3)) for x, k, _ in ev],
                         [("Down", 0.0)])

    def test_eor_is_this_neighbors_only(self):
        t = restart.measure.xr_time
        lines = restart.trace_lines(self.TRACE, 2026, t("Dec 8 15:29:00.000", 2026))
        self.assertEqual(restart.eor_times(lines), [t("Dec 8 15:29:17.692", 2026)])
        # SR-policy sweeps are not about this neighbor's routes.
        self.assertFalse(any("SR-policy" in line for _, line in lines))
        self.assertTrue(any("marked gr stale" in line for _, line in lines))


class ReplayMode(unittest.TestCase):
    """forwarding_state_after_crash = "replay" (#569). Expectations from
    the issue and RFC 4724 section 4.2: F = 1 needs CompleteReplay before any
    session, so the router keeps the table; a release by replay_timeout gives
    F = 0, so it removes what is still stale when the session returns."""

    def test_the_mode_is_written_as_a_toml_string(self):
        import tomllib
        cfg = tomllib.loads(restart.config_text("retain-replay"))["daemon"]
        self.assertEqual(cfg["forwarding_state_after_crash"], "replay")
        self.assertEqual(cfg["shutdown_mode"], "retain")
        self.assertGreater(cfg["replay_timeout"], 0)
        self.assertLess(cfg["replay_timeout"], cfg["graceful_restart_time"])
        # The store mode keeps its boolean spelling, and the default is false.
        self.assertIs(tomllib.loads(restart.config_text("retain-crash"))["daemon"]
                      ["forwarding_state_after_crash"], True)
        self.assertIs(tomllib.loads(restart.config_text("retain-f"))["daemon"]
                      ["forwarding_state_after_crash"], False)

    def test_every_configuration_names_a_restart_marker_on_the_state_directory(self):
        """#531: validation refuses graceful_restart_time > 0 without
        restart_marker; on the bind-mounted /lab it outlives the process."""
        import tomllib
        for name in restart.CONFIGS:
            cfg = tomllib.loads(restart.config_text(name))["daemon"]
            self.assertGreater(cfg["graceful_restart_time"], 0, name)
            self.assertEqual(cfg["restart_marker"], "/lab/restart-marker", name)

    def test_the_scenarios_predict_from_the_way_the_hold_ends(self):
        on_time = restart.SCENARIOS["sigkill-replay"]
        self.assertEqual((on_time["event"], on_time["pace"], on_time["predict"]),
                         ("KILL", "normal", "kept"))
        self.assertTrue(on_time["hard"])
        self.assertIs(on_time["fbit"], True)
        late = restart.SCENARIOS["sigkill-replay-timeout"]
        self.assertEqual((late["event"], late["pace"], late["predict"]),
                         ("KILL", "slow", "flushed-at-up"))
        self.assertFalse(late.get("hard"))
        self.assertIs(late["fbit"], False)
        # The slow replay outlasts the hold, so the timeout releases it.
        self.assertGreater(restart.SLOW_REPLAY, restart.REPLAY_TIMEOUT)
        self.assertIn("sigkill-replay", restart.CONTROL_SCENARIOS)

    def test_xr_s_forwarding_state_line(self):
        f = restart.fbit_received
        self.assertIs(f("Neighbor preserved the forwarding state during latest restart"), True)
        self.assertIs(f("Neighbor did not preserve the forwarding state during latest restart"),
                      False)
        self.assertIsNone(f(None))
        self.assertIsNone(f("something else about forwarding state"))

    def test_xr_s_stale_path_time(self):
        text = ("  Graceful restart is enabled\n  Restart time is 120 seconds\n"
                "  Stale path timeout time is 360 seconds\n")
        self.assertEqual(restart.stale_time(text), 360)
        self.assertIsNone(restart.stale_time("  Graceful restart is enabled\n"))


if __name__ == "__main__":
    unittest.main(verbosity=1)
