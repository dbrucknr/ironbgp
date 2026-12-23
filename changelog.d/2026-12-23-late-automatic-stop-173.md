## 2026-12-23 (ironbgp-session, ironbgpd: a late reset no longer ends the session that replaced the one it was for — issue #173)

The daemon resets a session when it reads an UPDATE that RFC 7606 §5.2 answers with a session reset.
The command did not say which session it was for. If the peer had already closed that connection and
come back (from about 1 s, the `IdleHoldTime`) while the daemon was behind on events, the new
Established session was sent the old one's NOTIFICATION and dropped.

`SessionCommand::AutomaticStop` now names its session by that session's UPDATE queue
(`SessionInfo::updates`), which closes when the session ends, and is ignored after that. A
maximum-prefix or operator stop names no session on purpose: it holds the peer down whatever
connection it has by then.

The state machine also handles `AutomaticStop` (RFC 4271 Event 8) in Connect, Active, `OpenSent` and
`OpenConfirm` as §8.2.2 says, instead of ignoring it there. The daemon never causes that: it can only
name a session that was Established.

API change in `ironbgp-session`: `SessionCommand::AutomaticStop(notification)` is now
`SessionCommand::AutomaticStop { session, notification }`.

Tests: `daemon/late_reset_tests.rs` (a real session and the real event loop; fails on the previous
code), `a_reset_applies_only_to_the_session_it_names`, and per state
`automatic_stop_before_established_drops_the_connection_and_retries` and
`a_lasting_stop_holds_whichever_side_of_an_automatic_stop_it_falls`.
