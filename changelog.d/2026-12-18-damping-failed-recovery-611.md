## 2026-12-18 (ironbgp-session: reconnect damping counts failed recovery attempts, not discarded duplicates — issue #611)

When both speakers dial each other, one of the two connections is closed (RFC 4271 §6.8). If
the peer closed it first, the session counted that as a failure and doubled its next wait,
although it carried on over the other connection. If the other then failed too, it counted
again: the waits before the next dials grew 2 s, 8 s, 32 s instead of 1 s, 2 s, 4 s. After a
router reboot, when both sides dial at once, that delayed the return of the routes.

A duplicate that is discarded while the other connection carries on no longer counts, and an
attempt in which both fail counts once (ADR-023). Failures before it still do. Waits still
double to `max_idle_hold_time`, and no default changes.

Tests check the time of every dial on a paused clock, for nine ways a collision can end and
six races that close both connections, and a property test runs random sequences of them.
