## 2026-12-20 (docs: RFC compliance tables cite only tests that exist — pilot-profile audit G3, G4)

The RFC compliance documents cited 84 names, in 111 places, that nothing in
the workspace defines: tests renamed or deleted since the row was written.
Most were in `crates/ironbgp-session/RFC.md`, which cited
`test_cease_subcodes_all_defined`, `test_attr_*_roundtrip` and a dozen
others that never existed under those names.

- Each row now cites the test that proves its clause, judged by what the
  test asserts. Where none does, the row says so: seven RFC 4486 Cease
  subcodes and all four RFC 6608 FSM Error subcodes round-trip, but no test
  checks the number each is sent as ("wire value untested"); the RFC 4486
  latch against another queued reset, the `is_rr_client` default and
  `cluster_id`, and ORIGINATOR_ID/CLUSTER_LIST stripping toward a
  confederation member are untested.
- RFC 4271 §9.2 (`crates/ironbgpd/RFC.md`): the row for absent mandatory
  attributes claimed a NOTIFICATION. RFC 7606 §3(d) requires
  treat-as-withdraw, which the daemon has done since 2026-07-16; the row now
  says so, with the RFC 7606 §5.2 session-reset exception, and cites the
  tests for both.
- Rows whose claim had gone stale were corrected: `TerminationReason` has no
  `Clean` variant; an unknown optional non-transitive attribute is dropped by
  the daemon, not discarded by the codec; "Out of Resources" is sent by the
  session for an unconsumed event backlog, and the stalled-peer reset these
  rows described was removed with #281; a sidecar entry with AS 0 refuses
  the sidecar rather than being skipped.
- `scripts/check-docs.py` (the CI Book job) now fails when one of these
  documents cites a test that no `fn` in the workspace defines. Deliberate
  exceptions (a fix's history, BIRD and kernel functions) are listed per
  document in the script; an entry for an `RFC.md` that is no longer cited
  fails too.
