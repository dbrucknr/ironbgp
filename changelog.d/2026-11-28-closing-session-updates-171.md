## 2026-11-28 (pathvectord: nothing more is accepted from a session the daemon is ending — issue #171)

After an UPDATE exceeded a peer's prefix limit, the daemon sent the Cease but kept the peer
registered until its `Terminated` event. UPDATEs the session had already queued still changed the
Adj-RIB-In, Loc-RIB, FIB, null routes and other peers' Adj-RIB-Out, drew a second Cease and pushed
out the restart deadline. A queued withdrawal that brought the peer back under the limit was
propagated normally.

RFC 4271 §6.7 lets the speaker terminate the connection at the limit, and §8.2.2 takes the
connection out of Established with that decision ("deletes all routes associated with this
connection", "drops the TCP connection"). `daemon/closing.rs` now records each session the daemon
has committed to ending, and its UPDATEs, End-of-RIB markers included, are ignored until the
session is over. A new session from the same peer is unaffected.

The same applies to the daemon's other teardowns, which had the same gap:

- an UPDATE-error session reset;
- a peer reset because its outbound UPDATE channel overflowed, from when the reset is issued;
- a peer being removed.

With the Graceful Restart "N" bit exchanged, the first two therefore retain the routes as they were
when the daemon decided, without changes queued behind that decision.

Tests: `closing_session_tests` (IPv4 and IPv6, latched and timed restart, both event-loop paths,
and `prop_nothing_changes_after_the_cease` over interleavings of UPDATE, `Terminated` and
`Established`).

Not covered: withdrawals carried by the exceeding UPDATE itself are still lost (`TODO.md`).
