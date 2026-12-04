## 2026-12-04 (pathvector-rpki: report duplicate announcements and unknown withdrawals — issue #92)

An RTR cache that announced a record the router already held, or withdrew one it did not hold,
was silently tolerated. RFC 8210 §5.6 says the router SHOULD raise Duplicate Announcement
Received (§12 code 7); §12 makes that and Withdrawal of Unknown Record (code 6) fatal.

Each Prefix PDU is now checked as it is staged. A contradiction is answered with the matching
Error Report carrying the PDU, the session is dropped, nothing of that transfer is published, the
last completed data stays in use and the next query is a Reset Query. A withdrawal in a Reset
Query response of a record the same response announced is code 0 (§5.5 allows only
announcements). A replay after an interrupted transfer, and an update overtaken by expiry, are
not conflicts. `RtrError` has a new variant, `RecordConflict`, and the public enum of the same
name says which kind. `DECISIONS.md` ADR-028 records the policy and its cost.

Tests: `regression_tests::record_conflicts` drives the client against a scripted cache (the four
defect tests fail on the previous code), and two property tests compare the staging rules with a
set model.
