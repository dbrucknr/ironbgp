## 2026-12-05 (pathvector-session, pathvectord: a retired session's NOTIFICATION survives a peer that keeps sending — #344, ADR-058)

PR #446 stopped an in-session close from resetting the connection, but
retirement (peer removal, configuration change, daemon shutdown) still
dropped the socket as soon as the NOTIFICATION was written. RFC 9293
§3.6.1 lets a peer keep sending on a half-closed connection, and data
"received after CLOSE is called" SHOULD draw a RST (SHLD-3). Linux sends
one and discards what it has not sent yet: here the Cease or Hard Reset,
queued behind UPDATEs a slow peer had not read. A Graceful Restart helper
that loses the connection without it keeps our routes as stale (RFC 4724
§4.2), where removal or a `withdraw` stop meant them gone (RFC 8538 §3.2).

A retiring session still reports `Retired` as soon as the NOTIFICATION is
written. Its connection now goes to a `CloseDrains`
(`SessionConfig::close_drains`), which reads it until the peer ends it, or
until the close deadline (`CLOSE_FLUSH_TIMEOUT` from the close, writing
included). An expiry is logged ("close drain expired, NOTIFICATION
delivery not confirmed") and counted in
`pathvector_session_close_drain_expired_total{peer}`. The daemon shares
one `CloseDrains` among its sessions, so a removed peer's drain stays
tracked. Shutdown waits for all drains at once, within the existing
sessions' budget, and reports those still running as
`Closed::unconfirmed` without failing the stop.
`NotificationDelivery::Written` is documented as a local write only.

Tests: `retire_delivers_notification` (fails without the fix:
`Connection reset by peer` and no Cease, with `Retired(Written)`) and its
control; `retire_drain` (paused clock: drain ends on the peer's close,
expiry at the deadline and its metric, deadline shared with the write,
zero window, failed write, concurrency, cancellation); and
`daemon::shutdown_drain_tests`. Those cover `withdraw` (Hard Reset) and
`retain` (Cease) delivered intact to a slow peer that keeps sending, four
held peers bounded by the one 2.5 s deadline, and a removed peer's drain.
Evidence from a real router's Graceful Restart helper is left to #283.
