## 2026-12-04 (pathvector-rpki: deadlines on a silent RTR cache, Retry Interval kept across reconnects — issue #93)

A connection attempt that never completed, a query that was never answered and an answer that
stopped part way through were waited on forever. The client now allows 30 s to connect and 60 s
without progress on a query, then drops the connection and retries; `status().last_error` says
what stalled. A transfer that keeps arriving has no total limit, Serial Notify does not count as
progress, and nothing is timed between queries. These limits are not RFC requirements
(`DECISIONS.md` ADR-029).

The Retry Interval a version 1 cache advertised was forgotten when the connection ended. It is now
honoured across reconnects (RFC 8210 §6), together with the other advertised intervals, until the
next completed sync. This can make the retry after a lost connection later than before: up to the
2 h the RFC allows.

For library users: `RtrConfig` has two new fields, `connect_timeout` and `response_timeout`, so a
struct literal without `..RtrConfig::default()` no longer compiles; `RtrError` has a new variant,
`TimedOut`, with the public enum `RtrWait`; and `RtrClient::spawn` now holds out-of-range
intervals to their ranges, with a warning, instead of using them as given.

Tests: `regression_tests::deadlines` runs the client over in-memory streams on a paused clock.
Of the eleven written before the fix, eight fail on the previous code and three are guards.
