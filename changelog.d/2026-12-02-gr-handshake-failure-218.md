## 2026-12-02 (pathvector-session, pathvectord: a failed handshake keeps routes retained for Graceful Restart — issue #218)

While a Graceful Restart peer's routes were retained, a new connection that
reached OpenConfirm and then got a NOTIFICATION or lost TCP flushed them. The
session reported `SessionTerminated` for a connection that never reached
Established, and the daemon, finding no Graceful Restart capability for it,
took the flush path.

RFC 4724 §4.2 bounds retained routes by "If the session does not get
re-established within the "Restart Time" that the peer advertised previously",
and RFC 8538 §2 applies a new OPEN's parameters "once the session has
transitioned into ESTABLISHED state". A failed handshake re-establishes nothing,
so it now leaves the retained routes and the original Restart Time deadline
alone, in every state before Established and whatever NOTIFICATION ended it,
Hard Reset included. RFC 8538 §3.2 ("Whenever a BGP speaker receives a Hard
Reset") does not say whether a Hard Reset on a connection that never reached
Established also ends routing state kept from an earlier session; keeping it is
this implementation's interpretation (ADR-016), and the Restart Time and stale
timer still bound the routes.

* `pathvector-session`: OpenConfirm no longer emits `SessionTerminated` on a
  NOTIFICATION or TCP failure, matching its other failures, OpenSent, Connect
  and Active, and the event's documented meaning ("after being Established").
* `pathvectord`: a `Terminated` that arrives while a restart window is open and
  no session has been Established since is ignored.

Tests: `daemon::gr_handshake_failure_tests` runs a real session and the event
loop over loopback for a TCP failure and a NOTIFICATION in OpenSent, and a TCP
failure, a Cease and a Hard Reset in OpenConfirm; it also checks the daemon's
decision for every termination reason. The deadline is compared with the next
`Established` held back from the event loop and after the loop has handled
everything queued before it, so a failure event that re-arms the deadline fails
the test however late it is processed. `fsm::tests::no_failure_before_established_reports_a_terminated_session`
covers Connect, Active, OpenSent and OpenConfirm.
