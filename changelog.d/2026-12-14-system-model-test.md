## 2026-12-14 (ironbgpd: a system-level model test across features)

Three defects (#546, #527, #570) passed tests whose models covered one feature
or one family. `daemon::system_model_tests` drives the real daemon state with
five mock peers through random interleavings of updates, originations, policy
changes, session loss, GR restarts, a daemon restart with replay, MRAI, queue
pressure and ROAs, in both families, and checks every peer's table, the FIB
and End-of-RIB against an independent model of RFC 4271 §9.1, RFC 4724,
RFC 9234 and RFC 8893. Negative controls show it finds each of those three
defects again, an egress validation term left out, an unchanged route
re-sent and withdrawals lost on a policy change (a new test-only mutant).
It found an unchanged route re-sent after its change was reverted while
queued (RFC 4271 §9.2), and independently found #369 and #323 again; these
are open and kept as ignored strict tests. See TESTING.md.
