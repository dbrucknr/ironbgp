## 2026-12-22 (ironbgpd: every send path keeps a peer's `advertisement_interval` — issue #180)

RFC 4271 §9.2.1.1: "Two UPDATE messages sent by a BGP speaker to a peer that advertise feasible
routes [...] MUST be separated by at least MinRouteAdvertisementIntervalTimer". Only route changes
through `propagate_to_all_peers` passed the MRAI gate. Toward a peer with an `advertisement_interval`,
these all went at once and were not recorded:

- a lost session's replacement;
- the Graceful Restart paths;
- the first change after a new session's table dump;
- a ROUTE-REFRESH or export re-evaluation walk, which sent a change the gate was holding.

Every path now decides through `MraiTracker::decide`: a visit's or replacement's announcement
starts the interval, and a change to a route the peer holds waits for it. A ROUTE-REFRESH re-sends
the route the peer holds, and the held change follows when the interval ends. Withdrawals still
bypass MRAI (ADR-091), including the Graceful Restart withdrawals of #703. With no interval, the
default, nothing changes. ADR-091 amended.

New tests: `daemon::mrai_all_paths_tests`, covering each path in both families. Before the fix,
five of its cases failed. Its negative control is `MraiOnChangesOnly`.
`a_stale_withdrawal_is_not_held_by_mrai` has the control `MraiHoldsWithdrawals`.
