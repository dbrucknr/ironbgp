## 2026-12-14 (ironbgpd tests: the unbindable management address is found, not assumed)

`a_management_address_that_cannot_be_bound_fails_startup` configured
198.51.100.1, on the assumption that no interface holds a documentation
address (RFC 5737). On a host where a container bridge held that address, the
daemon bound it and the test failed.

The test now uses the first RFC 5737 address that the host refuses to bind as
"not available". If every candidate can be bound, it fails with an
explanation. `the_address_found_cannot_be_bound` checks the address the search
finds. `the_search_fails_when_every_candidate_binds` is the negative control.
TESTING_LESSONS.md gains entry 23.

The startup-failure tests no longer decide on wall time. They wait for the run
to end, or for the health report to show startup finished without a failure,
which fails at once with that report rather than after a 10 s timeout. Each
wait keeps only a 120 s hang guard. `the_startup_verdict_fails_at_once_when_startup_succeeds`
is the control.
