## 2026-12-07 (pathvector-session, pathvector-sys: the Send Hold Timer counts what the peer acknowledged — issue #204)

**Behaviour change, Linux: a peer that stops reading is now closed within 9/8 of
the `SendHoldTime` of the last message its TCP took, even on an idle session.**
The RFC 9687 `SendHoldTimer` counted a message as sent when the local socket
accepted it. Behind a peer's zero receive window the socket kept accepting
KEEPALIVEs, 64 KiB of them (`TCP_NOTSENT_LOWAT`), and each restarted the timer:
about 28.7 hours at a 90 s `HoldTime` before the timer even started. RFC 9687
§4.1 drops the connection "because no BGP messages can be transmitted to its
peer", and §3 says a zero window stops a KEEPALIVE crossing "the network
socket". So a message now counts once the peer's TCP has acknowledged its last
byte (`SIOCOUTQ`, read after every write, at the deadline, and every eighth of
the `SendHoldTime` while a message is outstanding). Expiry goes the same way as
before: error log, `reason="send_hold_timer_expired"`, NOTIFICATION not waited
for, connection aborted. ADR-067.

Measured over loopback with a 4 s `SendHoldTime`: an idle session behind a
closed window, closed 4.0 s after the peer's last whole message (before: not in
30 s). With KEEPALIVEs alone at one a second it closed 58.2 s after going idle,
against 3,516 s before. A slow peer
that still reads is closed only if it completes no message for the
`SendHoldTime`: the boundary is about one message per `SendHoldTime`, measured
at 964–1,050 B/s for 4 KB UPDATEs against 1,007 predicted, 8.5 B/s at the
default 480 s. Before, in the same setup, a peer reading 5.7 KB/s was closed.

Until a peer's receive buffer fills, its TCP acknowledges what it is sent
whether or not BGP reads it; that is transmission by §4.1 and cannot be told
apart from a slow reader. macOS and other systems still count a written message
as sent (`TODO.md`).

Tests: `tests/send_hold_zero_window.rs` drives a real peer that stops reading
(fails without the fix) and a slow reader that must stay up, judged by the
peer's own record of when its TCP took each message; unit tests of the session's
looks against a mock that acknowledges on command; a property of the sink's
accounting against a model; `pathvector-sys::send_queue` on real sockets. Each
verdict was checked against a mutant.
