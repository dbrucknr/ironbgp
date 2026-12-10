## 2026-12-10 (tests: a harness port retry puts the originated-route store back — ADR-073 tests)

`forwarding_state_after_crash.rs` failed now and then, more often beside another test
process: "first start: left [true, true], right [false, false]". When `Site::start` gives
up on a daemon start because a port it chose was taken, that start has already read the
originated-route store and begun a new one (after a first start, or a damaged or
unreadable store). The retry read that new store intact and set the Forwarding State
bit the test expected clear. The daemon did what ADR-073 says; the retry was not the
start the test asked for. This is #455's defect for the planned-restart record, on the
store. The harness now puts the store back as it was before a failed attempt
(`StoreBeforeStart`). Two tests force the retry with a held management port:
`a_first_start_claims_nothing_after_a_harness_port_retry` and
`a_damaged_store_claims_nothing_after_a_harness_port_retry`. Both fail without the fix.
`a_damaged_store_claims_nothing` now checks `/readyz` unconditionally. TESTING_LESSONS.md
entry 18.
