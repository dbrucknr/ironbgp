## 2026-12-23 (ironbgp-session: a refused attempt counts once towards automatic_retry_limit — issue #647)

RFC 4486 §4 bounds "the number of consecutive automatic retries" after the peer refuses the session
with a Cease. The session counted refused connections instead. When both sides connect at once an
attempt has two, and a peer that refused both used up two retries, so the session gave up after
about half of `automatic_retry_limit` and stayed down until `StartPeer`.

An attempt now counts once if the peer refuses its connection, however the other one then fails, and
not at all if the session establishes over the other. The attempt that reaches the limit therefore
waits for its second connection (at most 240 s, that connection's OPEN timeout) before the session
stops, where it used to close it. The error log and
`ironbgp_session_automatic_restarts_stopped_total` come when the session does stop.

`automatic_retry_limit = 0` has no bound and is not affected. The same rule has applied to the wait
between restarts since #611 (ADR-023).

Tests, on a paused clock: `transport/tests/refusal_limit.rs`, where counting each connection gives 2
attempts instead of 4 at a limit of 3, and `an_attempt_that_goes_on_is_refused_at_most_once`.
