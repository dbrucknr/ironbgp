## 2026-12-08 (pathvectord: opt-in Forwarding State bit after a crash, backed by a durable originated-route store — ADR-073, issue #282)

After a crash the first OPEN had the Forwarding State bit clear, so a Graceful
Restart router removed every block it had kept for us as the session returned
(RFC 4724 §4.2). The new opt-in `[daemon] forwarding_state_after_crash`
(default off; same conditions as `forwarding_state_after_restart`) writes
every accepted origination and withdrawal to an originated-route store
(`originated_route_store`, default `<config>.originated`), flushed: an
origination before it is applied, a withdrawal after, so the store never lacks
a route the daemon originates. A start that reads the store back intact, before any session, sets F
for IPv4 and IPv6 unicast: the routes this speaker had originated were
preserved (RFC 4724 §§3, 4.1). The stored routes are not advertised; the
controller still replays, and End-of-RIB still waits for `CompleteReplay`
(ADR-062), which also drops the previous process's part of the store. A
missing, damaged or unreadable store, or one a failed write invalidated, gives
F = 0 and a log line; damage and failures are degraded reasons on `/readyz`
(`originated_store_corrupt`, `originated_store_unusable`,
`originated_store_failed`). A write failure never refuses the change.

Tests: `originated_store_tests` (every start outcome, torn tails, each kind of
damage, a full disk, a crash during compaction, a model of compaction),
`tests/forwarding_state_after_crash.rs` (SIGKILL of the real binary, F at a
loopback peer for each branch), the F decision for every combination, and
validation. The negative controls are listed in ADR-073.
