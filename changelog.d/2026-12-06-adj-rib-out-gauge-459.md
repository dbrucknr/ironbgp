## 2026-12-06 (pathvectord: RIB size gauges follow every change, including gRPC origination — issue #459)

`pathvectord_bgp_adj_rib_out_prefixes` and `pathvectord_bgp_loc_rib_prefixes`
were refreshed only by the event loop: at the end of a batch of session
events, and by two timers. Routes originated or withdrawn over the management
API never refreshed them, so on an origination-only speaker, whose peer sends
nothing, the Adj-RIB-Out gauge read 0 while the peer held every route. The
outbound pump's paced table walk did not refresh it either: after a 20,000
route initial walk the gauge read 1,092.
`pathvectord_bgp_adj_rib_in_prefixes` had the same shape on the RFC 8538
stale timer, and the Loc-RIB gauge on a Graceful Restart Restart Time
deadline.

The gauges are now set where the state they report changes, not by the
callers that change it. The per-peer Adj-RIB-In and Adj-RIB-Out gauges are
set in `sync_received` and `sync_advertised`, which derive the per-peer
counts the management API reports, so a gauge and the API can no longer
disagree. The Loc-RIB gauges are set at the end of `flush_pending`, which
every write that changes the Loc-RIB ends with; the event-loop arms that
skipped it (session terminated, session retired, Graceful Restart deadline)
now call it. The refresh is O(1) per peer per propagation pass, never per
route: about 100 ns per gauge set, measured in a release build.

`tests/rib_gauges.rs` starts the daemon, originates 40 routes to a peer that
sends nothing, withdraws 15, and checks each gauge and the API against the
test's own count; a second test checks the gauge after a 20,000 route
initial walk. Both fail on the previous code. In `gr_stale_timer_tests.rs`,
two event-loop tests on a paused clock check the Adj-RIB-In gauge after the
stale timer removes N − M of N routes, and the Loc-RIB and Adj-RIB-In gauges
after a Restart Time deadline; each fails with its part of the fix reverted.
