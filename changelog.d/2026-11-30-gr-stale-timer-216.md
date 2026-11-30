## 2026-11-30 (pathvectord: the RFC 8538 stale timer — issue #216)

**Behaviour change.** A route kept by Graceful Restart is now removed once it
has been stale for 180 seconds, by default. Before, only the peer's Restart Time
bounded it, and only until the session came back: a peer that returned and never
sent End-of-RIB kept its stale routes for good, and with the "N" bit repeated
restarts could keep them indefinitely.

* New per-peer `stale_route_time` (seconds, default 180, `0` disables), as RFC
  8538 §4.1 requires: "MUST support a (configurable) timer, called the "stale
  timer"", which may be disabled but "MUST NOT do so by default".
* The time runs from the session loss that made the route stale. Neither
  re-establishment nor a further loss restarts it for a route still stale; a
  route re-announced in between is timed from the later loss.
* It runs while the session is down too, so a Restart Time longer than the
  stale time no longer decides alone how long routes are kept. Raise
  `stale_route_time` for such peers.
* `AddPeer` (gRPC) does not carry the setting; dynamic peers use the default.

Also fixed: when End-of-RIB removed a returned peer's stale route and another
peer's route became best, the returned peer was not advertised it.

Tests: `daemon::gr_stale_timer_tests` drives the event loop with a paused clock
and a real session over loopback with repeated restarts;
`daemon::stale_timer::tests` checks the timing against a per-route model.
