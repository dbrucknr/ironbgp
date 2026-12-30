## 2026-12-23 (ironbgp-session: a received NOTIFICATION is not lost when a write fails first — issue #219)

A peer closes the connection behind its NOTIFICATION, so a write can fail while the NOTIFICATION
still waits unread, most easily while the daemon is behind on the session's events and has stopped
reading. The session then ended as a lost connection (`TerminationReason::Unclean`), and with
Graceful Restart the daemon kept the peer's routes where RFC 4724 §4 requires "the normal BGP
procedures". Before Established, a refusal lost this way did not count towards
`automatic_retry_limit`.

When a write fails the session now looks for a NOTIFICATION, whole or malformed, among what has
arrived, and ends by it if there is one. It asks the kernel directly, since tokio may not have
reported the data yet. The search takes at most 1,048,576 messages; past that, the session ends as a
lost connection.

UPDATEs that arrived before the NOTIFICATION and were not read are still lost with the connection.

Tests: `transport/tests/unread_notification.rs`, with one over TCP, and
`a_refusal_counts_when_a_write_fails_before_it_is_read`.
