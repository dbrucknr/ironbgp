## 2026-12-06 (pathvector-session: a collision candidate completes its handshake when the session's connection fails — issue #165)

A staged RFC 4271 §6.8 collision candidate whose OPEN was already validated was
installed on a session that had just fallen to Idle (a decode error, #397; a
NOTIFICATION; a rejected OPEN; a hold timer). Idle ignores the `TcpConnected` and
OPEN that followed (§8.2.2: "Any other event (Events 9-12, 15-28) received in the
Idle state does not cause change"), so the candidate was left open and unanswered
until a timer disposed of it. This happens on a reconnect after a restart or
failover when both speakers dial and the peer closes its losing connection early.

The candidate is treated as the connection with its own state machine that it is
(§8.2.1, §8.2.1.2). If the session is to restart by itself, it leaves Idle by
Event 5 (`AutomaticStart_with_PassiveTcpEstablishment`, new
`FsmInput::AutomaticStartPassive`) into Active, takes the candidate (Event 17),
answers its OPEN with a KEEPALIVE (Event 19) and is Established only on the
candidate's KEEPALIVE (Event 26). If the session is held down, the candidate gets
Cease / Connection Rejected (RFC 4486 §4). A candidate whose OPEN is read after
the failure gets the same treatment instead of being refused. ADR-062.

Tests: `transport/candidate_idle_tests.rs` (decode error in both orders, a candidate
that cannot complete then a normal restart, a held-down session, simultaneous dial
on reconnect with each identifier ordering, and negative controls for half-open
adoption and for reviving a held-down session); `tests/error_recovery.rs`'s
staged-connection test now expects recovery over that connection.
