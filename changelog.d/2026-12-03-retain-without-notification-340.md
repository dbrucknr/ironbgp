## 2026-12-03 (pathvectord: a `retain` stop keeps a Graceful Restart peer's routes without the "N" bit — issue #340)

`shutdown_mode = "retain"` sent every peer a Cease / Administrative Shutdown. A peer that
negotiated Graceful Restart **without** the RFC 8538 "N" bit flushes our routes on any
NOTIFICATION (RFC 4724 §4), so for it `retain` was no gentler than `withdraw`.

Now `retain` closes that peer's connection **without a NOTIFICATION**, and the peer keeps our
routes as stale, as RFC 4724 §4.2 has it do when the TCP session terminates. A peer that
exchanged "N" still gets the plain Cease (RFC 8538 §4), and a peer without Graceful Restart
still gets the Cease and flushes. `withdraw` is unchanged. Such a peer receives no
`shutdown_message`; the log says `closing without a NOTIFICATION` for it. See the matrix under
"Stopping pathvectord" in the README and ADR-026.

`pathvector-session`: new `SessionCommand::StopForRestart(NotificationMessage)` (the session
decides from the last established session's OPENs whether to send the NOTIFICATION),
and `FsmInput::CloseWithoutNotification` (a stop that sends no NOTIFICATION).

`pathvector-e2e`: the harnesses run the pathvectord image named by
`PATHVECTOR_E2E_DAEMON_IMAGE` when it is set.
