## 2026-12-02 (pathvector-session: a late outbound dial no longer replaces an adopted inbound connection, and collision candidates get our OPEN — issues #364, #366)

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
higher, and an inbound candidate wins when the peer's is higher, as before.

Every §6.8 collision candidate, inbound or our own late dial, is now sent our
OPEN as soon as it is staged (issue #366). Candidates used to stay silent until
adopted. Two pathvector speakers that each held the other's connection as a
candidate then waited on each other until the 240 s OpenSent hold timer
expired. That happened when both adopted the inbound connection first, or both
adopted their own dial first. RFC 4271 §8.2.1 instantiates a state machine "for
each incoming connection", which sends an OPEN on Event 16 or 17 (§8.2.2), and
§6.8 resolves the collision "Upon receipt of an OPEN message". An adopted
candidate is not sent a second OPEN. A candidate that is not kept now has our
OPEN, so it gets a NOTIFICATION before it is closed:

- Cease / Connection Collision Resolution when it loses §6.8, including against
  an Established connection;
- Cease / Connection Rejected (RFC 4486 §4) when it is not a collision;
- Hold Timer Expired when its OPEN never arrives;
- the stop's own NOTIFICATION when the session is stopped.

A candidate whose connection fails before its OPEN arrives is adopted, not
rejected. GR-reconnect candidates (RFC 4724 §4.2) are unchanged.

Tests: `transport::late_dial_tests` covers a late dial succeeding (with no OPEN
from the peer, against a higher-ID peer, and against a lower-ID peer) and
failing in Connect, both outcomes after Established, the ConnectRetry abort, and
the identifier rule. `two_sessions_that_adopt_inbound_first_both_establish` and
`two_sessions_whose_dials_complete_first_both_establish` run two real sessions
against each other over crossed loopback connections, and both fail without
the fix. Every behavioural test fails without the fix.
