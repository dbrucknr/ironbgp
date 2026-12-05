## 2026-12-04 (pathvectord: replace a peer's session task that dies — issue #223, ADR-032)

A session task that panicked, or ended without being retired, while its peer stayed
configured was only reported (`peer_session_task_dead`). The peer kept every route it
had sent, its Adj-RIB-Out still counted as sent, and no session was started until
`RemovePeer`. A daemon originating blocks would stop changing them with nothing
recovering.

The death is now handled as the lost connection it is to the peer (RFC 4271 §8.2.2
Event 18): an Established session is torn down through the same path as a connection
that dropped without a NOTIFICATION. Without Graceful Restart the peer's routes are
deleted and withdrawn from the other peers, and its Adj-RIB-Out is reset. With Graceful
Restart they are retained as stale under RFC 4724 §4.2, bounded by the peer's Restart
Time. The command processor then spawns a replacement session from the peer's
configuration, as `AddPeer` does, after 1 s, doubling with each death in a row up to
5 min (a death 10 min after the previous one starts over). The replacement is not
started while the startup gate or a maximum-prefix hold-down holds the peer.

The peer stays in the degraded reason `peer_session_task_dead` until the replacement is
Established or the peer is removed. Deaths are counted in
`pathvectord_task_failures_total{task="peer_session"}` and replacements in the new
`pathvectord_task_restarts_total{task="peer_session"}`.

Tests: `daemon/session_task_death_tests.rs` runs real session tasks over loopback TCP,
injecting a panic into the session task through its transport, and reads what peers are
told off the wire: withdrawal to another peer and re-establishment without GR (fails on
the previous code), retention with GR, a repeated death backing off while reported
degraded, and removal during the backoff. `daemon/session_restarts.rs` checks the
schedule; `daemon/supervision_tests.rs` checks `/readyz` through the real composition
root.
