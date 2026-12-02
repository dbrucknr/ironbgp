## 2026-12-02 (pathvector-session, pathvectord: answer a peer's ROUTE-REFRESH — issue #301)

Issue [#301](https://github.com/dbrucknr/pathvector/issues/301). `pathvectord` advertised the Route
Refresh capability but sent nothing when a peer asked for its routes again. RFC 2918 §4: "the BGP
speaker shall re-advertise to that peer the Adj-RIB-Out of the <AFI, SAFI> carried in the message,
based on its outbound route filtering policy", and a request for a family "that the speaker didn't
advertise ... shall ignore such a message".

The FSM now emits `FsmOutput::RouteRefreshRequested` for a normal request (RFC 7313 subtype 0) for a
family our OPEN advertised, and the transport forwards it as the new `SessionEvent::RouteRefresh`.
The daemon re-evaluates the peer's IPv4 or IPv6 unicast table under its current export policy and
sends it through the same buffer and UPDATE channel as the table dump, so the overflow behaviour of
#281 applies unchanged; no End-of-RIB follows. BoRR/EoRR (Enhanced Route Refresh is not advertised)
and unknown subtypes (RFC 7313 §5) are ignored and logged. A ROUTE-REFRESH is now accepted whenever
our OPEN advertised the capability, as RFC 2918 §4 conditions sending on "received the Route Refresh
Capability from its peer"; it used to require the peer's capability too and answered with an FSM
Error otherwise.

Tests: `pathvector-session` `fsm/route_refresh_tests.rs` and `tests/route_refresh.rs` (raw frames
over TCP); `pathvectord` `daemon/route_refresh_tests.rs`, which checks the UPDATEs the peer is sent,
export-policy filtering, unnegotiated and unadvertised families, and that an oversized refresh
stalls and resets the peer like a dump. Not verified against a live peer.
