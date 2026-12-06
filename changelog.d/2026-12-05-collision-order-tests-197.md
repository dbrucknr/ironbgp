## 2026-12-05 (pathvector-session: deterministic collision-order tests — issue #197)

#365 made a staged collision candidate adoptable whether its OPEN is read
before or after the primary connection fails (RFC 4271 §8.2.2, `OpenSent`,
Event 18: "changes its state to Active"; §6.8: "a connection collision cannot
be detected with connections that are in Idle, Connect, or Active states"). The
two tests for the two orders did not fix the order: one yielded twenty times
before closing the primary, the other slept 100 ms after closing it.

Both now order by observation. The session reports its FSM state after each
input it processes, and reports the state in which it validated a candidate's
OPEN; the OPEN-first test closes the primary only after the candidate was
validated in `OpenSent`, and the failure-first test sends the candidate's OPEN
only after the session reported `Active`. Neither waits for a fixed time.

The crate gains a test-only `mutants` module, as `pathvector-rib` and
`pathvectord` have. Three committed negative controls switch on
`CandidatePairedWithFailedPrimary` (the check before #365) or
`CandidateNotAdoptedAfterPrimaryFails` and show the candidate is then closed
with Cease / Connection Rejected instead of adopted.
