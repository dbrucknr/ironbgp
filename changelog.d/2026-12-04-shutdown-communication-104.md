## 2026-12-04 (pathvector-session: a peer's shutdown communication is checked and logged — issue #104)

The reason a peer gives when it ends a session (RFC 9003) was never logged,
and `decode_shutdown_message` accepted a Length longer than the data.

- A received communication is logged at info with the peer and the error,
  for Administrative Shutdown and Administrative Reset, also inside a Hard
  Reset (RFC 8538 §5.2). It is written escaped, since the peer chooses it.
- A Length past the data, or text that is not UTF-8, is logged as a warning
  with the octets in hexadecimal and is never read as text.
- **API:** `NotificationMessage::shutdown_communication` and
  `ShutdownCommunication` say which of these a NOTIFICATION holds.
  `decode_shutdown_message` now returns `None` for a Length past the data.

Tests: `message/shutdown.rs` and `tests/shutdown_communication_log.rs`.
