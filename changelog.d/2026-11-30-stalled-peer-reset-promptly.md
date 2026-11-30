## 2026-11-30 (pathvectord: a peer whose outbound channel overflows is reset at once — related to issue #281)

An UPDATE that does not fit a peer's outbound channel is dropped and the peer is
marked stalled, to be reset so that it is sent the table again. Only the event
loop's batch handler and some of its timers acted on the mark. A stall caused by
anything else, such as originating or withdrawing a route or changing an export
policy through the management API, left the session Established with routes
missing or stale until some unrelated session event or timer came along. With
peers that send no UPDATEs, none might. The same applied to RPKI revalidation
and to a session teardown's withdrawals to other peers.

Recording a stall now wakes the event loop, which resets the peer with Cease /
Out of Resources (RFC 4486 §4). Events already queued are handled first, as
before. Until the reset, RFC 4271 §3.1 leaves the peer no other way to learn
that a route was withdrawn.

One consequence to know about: a single batch that needs more UPDATEs than the
channel holds now resets the peer straight away instead of leaving it with part
of the table. Issue #281 covers that overflow, including a table too large to be
dumped again; this change does not fix it.

The recovery deadline and what to watch are in `pathvectord/README.md`,
"Outbound queue overflow and recovery".

Tests: `daemon::stalled_peer_tests` drives the gRPC API with two real sessions,
one with its queue full: both origination calls, both withdrawal calls, import
and export policy changes and `RemovePeer`, comparing prefixes and attributes
after the reconnect; plus a lost session. All fail without the fix.
`daemon::event_loop::timers::tests::a_reset_waits_for_queued_events` covers the
ordering.
