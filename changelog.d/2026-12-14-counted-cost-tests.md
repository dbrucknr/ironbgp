## 2026-12-14 (ironbgpd: counted-cost tests for flushes, UPDATEs and shared attributes)

Two performance regressions reached `main` unnoticed: the originated-route store
flushing once a hold (#536, fixed by #548), and a resend of unchanged routes (#440).
Timed benchmarks cannot run in every PR, so these tests count the work instead,
which is deterministic and takes seconds: store flushes for a 2.9M-route load
(ADR-088), UPDATEs per management batch and per single change (RFC 4271 §3.1,
§4.3, §9.2; ADR-022, ADR-068), and attribute allocations for originated routes
in the Loc-RIB and each Adj-RIB-Out (ADR-025). Each bound is derived from the
design or the RFC, and each has a negative control: a test-only mutant that
puts the regression back (flush per hold, one route an UPDATE, a withdrawal
before every announcement, unchanged routes resent, originations not interned)
and must fail it. See TESTING.md, "Counted-cost tests".
