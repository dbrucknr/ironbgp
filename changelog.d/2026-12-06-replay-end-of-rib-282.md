## 2026-12-06 (pathvectord: End-of-RIB waits for `CompleteReplay`, not the replay timeout — issue #282)

With `replay_timeout` set, a replay that outlasted the timeout got End-of-RIB after a partial
table: the timeout started the sessions, and each initial walk then ended in End-of-RIB over what
had been replayed so far. RFC 4724 §4.2 has a Graceful Restart peer that kept our routes (F set,
as after a planned restart with `forwarding_state_after_restart`, or on a reconnect within the
process) "immediately remove any routes from the peer that are still marked as stale" at
End-of-RIB, so every block the controller had yet to replay was lifted. Whether it happened
depended on the timeout being longer than the replay.

Now End-of-RIB is never sent for an originated table the controller has not declared complete
(ADR-062). The timeout only starts the sessions, which carry what has been replayed and the rest
as it comes; End-of-RIB goes on every session when `CompleteReplay` is called, however late
(it still answers `TIMED_OUT`), after every route accepted before the call, however far behind
a slow peer is: the call sets a barrier on everything each session owes, whether queued as a change, queued by a walk, or still owed by a policy re-evaluation under way. A controller that never calls it gets no End-of-RIB from that
process: a peer keeps what it retained up to its own stale timer (RFC 8538 §4.1). The wait is
visible as `pathvectord_replay_incomplete` and `pathvectord_replay_incomplete_seconds`, and after
the timeout as `replay_incomplete`, degraded, on `/readyz`. `replay_timeout = 0` is unchanged.

Tests: `replay_gate.rs` (a 2,000-route replay paced to outlast the timeout; a late
`CompleteReplay`; none at all), `forwarding_state_after_restart.rs` (F set after a planned
restart, replay slower than the timeout), `replay_end_of_rib_tests.rs`, `replay_tests.rs` (a day
past the timeout on a paused clock), `end_of_rib_follows_every_route_accepted_before_complete_replay`
(a peer that is not reading while 20,000 large routes queue), `end_of_rib_follows_a_replay_queued_by_a_policy_reevaluation`, and the gate and queue unit tests,
including a randomized one for the barrier. Each integration test
fails on the previous `main` at its End-of-RIB assertion.
