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

Tests: `daemon::stalled_peer_tests` (real session over loopback: origination,
withdrawal and export-policy change, comparing the table the peer holds after
reconnecting; session teardown through the event loop) and
`daemon::event_loop::timers::tests::a_reset_waits_for_queued_events`.
