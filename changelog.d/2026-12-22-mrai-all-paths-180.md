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

The interval also starts where the UPDATE is handed to the session, not at the decision (Codex
review): a decision that waited in a full queue past the interval, and changed again once sent,
went at once, two UPDATEs for the destination less than the interval apart. Two routes selected
before either goes are one UPDATE of the last. A ROUTE-REFRESH's re-send does not postpone a held
change, however often the peer asks (`refreshes_do_not_postpone_a_held_change`, control
`MraiResendRestartsInterval`). A
re-evaluation's or ROUTE-REFRESH's hold now wakes the event loop for its release, instead of waiting
for the next 1 s heartbeat.

New tests: `daemon::mrai_all_paths_tests`, covering each path in both families. Before the fix,
five of its cases failed. Its negative control is `MraiOnChangesOnly`.
`a_stale_withdrawal_is_not_held_by_mrai` has the control `MraiHoldsWithdrawals`. The stalled-queue
cases (31 s, and the 1 s control) and the model's `a_decision_sent_after_an_expiry_starts_the_interval`
have the control `MraiStampsAtDecision`; `a_reevaluation_late_in_the_interval_is_released_at_its_end`
runs through the event loop, with the control `MraiLoopNotWoken`.
