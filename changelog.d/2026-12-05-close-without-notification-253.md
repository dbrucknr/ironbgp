## 2026-12-05 (pathvector-session: a closing session's NOTIFICATION is no longer lost to a reset, and a KEEPALIVE already received restarts the HoldTimer — #253)

Two defects, found together as the cause of
`no_gap_reaches_the_hold_time_during_a_long_dump` failing under load with
"the session ended: Closed" and no NOTIFICATION.

**A NOTIFICATION lost to a TCP reset.** RFC 4271 §6 ("a NOTIFICATION
message ... is sent, and the BGP connection is closed"), §6.5 for Hold
Timer expiry, and §8.2.2 (Established, Event 2: "sends the NOTIFICATION
message with a Cease") require the NOTIFICATION. RFC 9687 §4.3 excuses it
only for `SendHoldTimer_Expires`. The session wrote the NOTIFICATION behind
UPDATEs the peer had not read yet, stopped reading the connection, and
dropped it as soon as the kernel had taken the last byte. If any of the
peer's data was still unread, such as a KEEPALIVE that arrived after the
close, Linux reset the connection instead of closing it (RFC 1122
§4.2.2.13: "SHOULD send a RST to show that data was lost"). The reset
discarded everything the kernel had not sent: the rest of the UPDATEs and
the NOTIFICATION. With the "N" bit (RFC 8538), a lost Hard Reset also makes
the peer keep the session's routes as stale instead of flushing them.

Now, once a closing connection has written everything, the session shuts
down its sending side (a FIN after the NOTIFICATION). It keeps reading and
discarding until the peer ends the connection, within the existing 5 s
`CLOSE_FLUSH_TIMEOUT`, and then drops the socket with nothing unread. A
retiring session still reports `Retired` without waiting for the peer: it
shuts down its side and discards what has already arrived. A Send Hold
Timer close still aborts at once.

**A HoldTimer expiry with the peer's KEEPALIVE already in the socket.**
§8.2.2 (Established, Event 26): a received KEEPALIVE "restarts its
HoldTimer". Before expiring, the session reads messages that have already
arrived (`HoldGrace`). But it sees a socket as readable only after tokio's
reactor has polled the operating system. A starved process (a host under
load) could find the timer overdue before the reactor had looked again, and
expire with a KEEPALIVE that had been in the socket for up to 0.8 s. The
instrumented failures showed 19 bytes waiting, exactly one KEEPALIVE. Now,
once per expiry, the session yields to the runtime, which turns the reactor
before resuming it, and only then reads and decides.

Tests:
- `close_delivers_notification::a_cease_queued_behind_updates_survives_data_the_peer_sends_after_the_close`
  uses real loopback TCP with a 4 KiB peer receive buffer. Without the fix
  it fails in every run: the peer reads 39,600 bytes of UPDATEs, then
  `Connection reset by peer`, with no Cease. Its control,
  `..._reaches_a_peer_that_says_nothing_more`, passes either way. That
  shows the unread data is what triggers the reset.
- `hold_timer_unseen_keepalive::a_keepalive_in_the_socket_when_the_hold_timer_falls_due_restarts_it`
  writes the peer's KEEPALIVE, then blocks the runtime's only thread for
  3.2 s, longer than the 3 s Hold Time. Without the fix it fails in every
  run with `HoldTimerExpired`. Its control,
  `the_same_stall_without_a_keepalive_expires_the_hold_timer`, shows that
  a genuine expiry still happens.
- `schedule::tests::hold_grace_turns_the_reactor_once_per_restart`.
