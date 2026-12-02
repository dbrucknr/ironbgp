## 2026-12-02 (pathvector-session: a late outbound dial no longer replaces an adopted inbound connection — issue #364)

In Connect the session dials the peer. If the peer's own connection arrived
first, the session adopted it, sent its OPEN on it and moved to OpenSent, but
left the dial running. When the dial completed, the session silently replaced
the adopted connection with it: the peer saw our OPEN and then a close with no
NOTIFICATION, and the session waited on a connection on which no OPEN had been
sent. If the dial failed instead, the failure was taken as a TCP failure of the
adopted connection and the session moved to Active without closing it. This
caused the `replay_gate` flake (14 failures in 40 runs under load).

RFC 4271 §8.2.2 makes the adopted connection the session's connection (Connect
and Active, Event 17), and in OpenSent says a later Tcp_CR_Acked (Event 16)
means "a second TCP connection may be in progress. This second TCP connection
is tracked per Connection Collision processing (Section 6.8) until an OPEN
message is received." The session now does that. In OpenSent or OpenConfirm a
late dial is staged as a §6.8 collision candidate, like a second inbound
connection. In Established it is closed (§6.8: "a connection collision with an
existing BGP connection that is in the Established state causes closing of the
newly created connection"). A late dial failure is ignored. A ConnectRetry in
Connect aborts the previous dial before starting a new one (§8.2.2 Connect,
Event 9).

§6.8 retains "the connection initiated by the BGP speaker with the
higher-valued BGP Identifier". The resolution now applies that to which side
initiated the candidate. A late dial (ours) wins when the local identifier is
higher, and an inbound candidate wins when the peer's is higher, as before. A
losing late dial had no OPEN sent on it, so it is closed without a NOTIFICATION
(§8.1.1, `SendNOTIFICATIONwithoutOPEN` is not supported). A losing adopted
connection gets Cease / Connection Collision Resolution.

Tests: `transport::late_dial_tests` covers a late dial succeeding (with no OPEN
from the peer, against a higher-ID peer, and against a lower-ID peer) and
failing in Connect, both outcomes after Established, the ConnectRetry abort, and
the identifier rule. Every behavioural test fails without the fix.
