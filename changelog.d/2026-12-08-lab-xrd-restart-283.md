## 2026-12-08 (lab: restarts and session resets judged at Cisco XRd — issue #283)

`lab/xrd-restart` stops and starts pathvectord against XRd vRouter with
Graceful Restart on both sides (SIGTERM with `shutdown_mode` `withdraw` and
`retain`, SIGKILL, a planned restart with `forwarding_state_after_restart`,
and a controller slower than `replay_timeout` after a crash and after a
planned restart), or resets the session from the router (`clear bgp`, with
and without `graceful`), and judges from the router alone what it did with
the routes. Each run withdraws one block and adds one inside the outage. The
verdicts: whether the table was short at any poll of XR's RIB or CEF, and
when (before or after the session returned); which routes XR installed again
(a census of every BGP route's RIB age, and 200 sampled `Installed` and
`Updated` times); End-of-RIB received after `CompleteReplay`; and the router
ending with exactly the desired set. XR's BGP trace records when it marked
the routes stale and how many it purged. Five negative controls (a short
replay, an obsolete block replayed, no `CompleteReplay`, one route flapped,
a tenth of the table withdrawn for 5 s) each stop the run on the check they
break; `test_restart.py` (`cargo test -p pathvector-lab --test xrd_restart`)
checks the verdict logic.

Findings on XRd vRouter 25.2 at 100k, 1M and 2.9M routes, all matching
RFC 4724 §4 and §4.2 except as noted: `withdraw` and a hard `clear bgp`
flush the routes at the stop; a planned restart (F = 1), the same with a
slow controller, and `clear bgp ... graceful` keep the whole table with no
route installed again, and remove only the withdrawn block, at End-of-RIB.
With F = 0 (SIGKILL, or `retain` without `forwarding_state_after_restart`)
XR does not purge the stale routes at once but in a tree walk a short fixed
delay after the session is up, removing only what the replay has not yet
re-sent: part of the table at 100k (none of it in the `sigterm-retain` run,
whose whole replay and End-of-RIB came first), most of it at 1M and 2.9M.
This explains why an earlier test lost nothing after a crash at
100,000 routes; that does not hold at 1M or 2.9M.
